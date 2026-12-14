//! `AppView` methods — BIOS Setup explorer: pick an image, parse it.

// `use crate::gui::*` pulls the parent prelude (gpui, AppView, the
// `push_log` infra) into scope, same as the other app/ submodules.
use crate::gui::*;
use crate::uefi::edit::EditKey;

impl AppView {
    /// Open the file picker, load a BIOS image, and parse it into
    /// resolved Setup settings for the BIOS pane to render.
    ///
    /// **Deferred via cx.spawn** for the same reason as `pick_hex_file`:
    /// the native file dialog pumps its own modal loop, and opening it
    /// synchronously from a click handler while an Input is focused
    /// panics gpui with "RefCell already borrowed". The spawn lets the
    /// click-handler borrow drop first.
    ///
    /// Parsing a full flash image walks every firmware volume and
    /// decompresses sections, so it runs in a background task off the
    /// UI thread; only the finished `Vec<Setting>` is handed back.
    pub fn pick_bios_file(&mut self, cx: &mut Context<Self>) {
        let start_dir = self.prefs.dialog_dir();
        cx.spawn(async move |weak, cx| {
            let mut dialog = rfd::AsyncFileDialog::new()
                .add_filter("BIOS images", &["bin", "rom", "fd"])
                .add_filter("All files", &["*"]);
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let Some(handle) = dialog.pick_file().await else {
                return;
            };
            let path = handle.path().to_path_buf();

            // Read + parse off the UI thread: a 16 MB image with LZMA /
            // Tiano volumes is too heavy to block the frame on.
            let parsed = cx
                .background_spawn(async move {
                    std::fs::read(&path).map(|bytes| {
                        let model = crate::uefi::extract_model(&bytes);
                        let ifd = crate::ifd::parse(&bytes);
                        (path, model, ifd, bytes)
                    })
                })
                .await;

            weak.update(cx, |this, cx| {
                match parsed {
                    Ok((path, model, ifd, bytes)) => {
                        this.push_log(format!(
                            "Parsed BIOS image: {} ({} Setup settings, {} menu pages)",
                            path.display(),
                            model.settings.len(),
                            model.tree.len()
                        ));
                        if let Some(parent) = path.parent() {
                            this.prefs.last_hex_dir = Some(parent.to_path_buf());
                            let _ = this.prefs.save();
                        }
                        this.bios_input_path = Some(path);
                        this.bios_image = Some(Arc::new(bytes));
                        this.bios_edits.clear();
                        this.bios_numeric_edit = None;
                        this.bios_settings = Some(Arc::new(model.settings));
                        this.bios_tree = Some(Arc::new(model.tree));
                        this.bios_boot = Some(Arc::new(model.boot));
                        this.bios_id = Some(model.bios_id);
                        this.bios_ifd = ifd;
                        this.bios_selected_form = None;
                        this.rebuild_bios_nav(cx);
                    }
                    Err(e) => this.push_log(format!("BIOS parse failed: {e}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Repopulate the navigator tree from the loaded image: "Boot
    /// order" (when there is one), "All settings", then the menu tree,
    /// fully expanded, with "All settings" selected.
    fn rebuild_bios_nav(&mut self, cx: &mut Context<Self>) {
        use gpui_kit::component::tree::TreeItem;
        fn add(
            nodes: &[crate::uefi::FormNode],
            rows: &mut Vec<(Option<String>, usize)>,
        ) -> Vec<TreeItem> {
            nodes
                .iter()
                .map(|n| {
                    let id = rows.len().to_string();
                    rows.push((Some(n.title.clone()), n.setting_count));
                    TreeItem::new(id, n.title.clone())
                        .expanded(true)
                        .children(add(&n.children, rows))
                })
                .collect()
        }
        let mut rows = Vec::new();
        let mut items = Vec::new();
        if self.bios_boot.as_ref().is_some_and(|b| !b.is_empty()) {
            rows.push((Some(crate::gui::BIOS_BOOT_VIEW.to_string()), 0));
            items.push(TreeItem::new("0", "Boot order"));
        }
        let all_ix = rows.len();
        items.push(TreeItem::new(all_ix.to_string(), "All settings"));
        rows.push((None, 0));
        if let Some(tree) = &self.bios_tree {
            items.extend(add(tree, &mut rows));
        }
        self.bios_nav_rows = std::sync::Arc::new(rows);
        self.bios_nav.update(cx, |nav, cx| {
            nav.set_items(items, cx);
            nav.set_selected_index(Some(all_ix), cx);
        });
    }

    /// Select a form in the BIOS navigator (or `None` for "all
    /// settings"), scrolling the settings list back to the top.
    pub fn select_bios_form(&mut self, form: Option<String>, cx: &mut Context<Self>) {
        self.bios_selected_form = form;
        self.bios_scroll
            .scroll_to_item(0, gpui::ScrollStrategy::Top);
        cx.notify();
    }

    /// Pick a second BIOS image, diff its settings against the loaded
    /// one, and open the result in the diff window. Deferred dialog +
    /// background parse, like the open picker.
    pub fn pick_bios_compare(&mut self, cx: &mut Context<Self>) {
        let Some(a_settings) = self.bios_settings.clone() else {
            return;
        };
        let a_name = self
            .bios_input_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "(loaded image)".into());
        let start_dir = self.prefs.dialog_dir();
        cx.spawn(async move |weak, cx| {
            let mut dialog = rfd::AsyncFileDialog::new()
                .add_filter("BIOS images", &["bin", "rom", "fd"])
                .add_filter("All files", &["*"]);
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let Some(handle) = dialog.pick_file().await else {
                return;
            };
            let bpath = handle.path().to_path_buf();
            let b_name = bpath
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "(image B)".into());

            let parsed = cx
                .background_spawn(async move {
                    std::fs::read(&bpath).map(|bytes| crate::uefi::extract_settings(&bytes, None))
                })
                .await;

            weak.update(cx, |this, cx| {
                match parsed {
                    Ok(b_settings) => {
                        let diffs = crate::uefi::diff_settings(&a_settings, &b_settings);
                        this.push_log(format!(
                            "BIOS diff vs {b_name}: {} setting(s) differ",
                            diffs.len()
                        ));
                        this.open_bios_diff(diffs, a_name, b_name, cx);
                    }
                    Err(e) => this.push_log(format!("Compare load failed: {e}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Toggle the "changed from default only" filter.
    pub fn toggle_bios_changed_only(&mut self, cx: &mut Context<Self>) {
        self.bios_changed_only = !self.bios_changed_only;
        self.bios_scroll
            .scroll_to_item(0, gpui::ScrollStrategy::Top);
        cx.notify();
    }

    /// Save the loaded Setup settings as JSON via a file dialog. The
    /// dialog is deferred (cx.spawn) for the same RefCell-borrow reason
    /// as the open picker.
    pub fn export_bios_json(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self.bios_settings.clone() else {
            return;
        };
        let default_name = self
            .bios_input_path
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| format!("{}-settings.json", s.to_string_lossy()))
            .unwrap_or_else(|| "bios-settings.json".to_string());
        let start_dir = self.prefs.dialog_dir();
        cx.spawn(async move |weak, cx| {
            let mut dialog = rfd::AsyncFileDialog::new().set_file_name(default_name);
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let Some(handle) = dialog.save_file().await else {
                return;
            };
            let path = handle.path().to_path_buf();
            let result = serde_json::to_string_pretty(&*settings)
                .map_err(|e| e.to_string())
                .and_then(|json| std::fs::write(&path, json).map_err(|e| e.to_string()));
            weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.push_log(format!(
                        "Exported {} settings → {}",
                        settings.len(),
                        path.display()
                    )),
                    Err(e) => this.push_log(format!("BIOS export failed: {e}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Queue `value` for the setting at `key`; setting it back to the
    /// image's own value drops the edit.
    pub fn set_bios_edit(&mut self, key: EditKey, value: u64, cx: &mut Context<Self>) {
        let original = self.bios_setting(&key).and_then(|s| s.value);
        if original == Some(value) {
            self.bios_edits.remove(&key);
        } else {
            self.bios_edits.insert(key, value);
        }
        cx.notify();
    }

    pub fn discard_bios_edits(&mut self, cx: &mut Context<Self>) {
        self.bios_edits.clear();
        self.bios_numeric_edit = None;
        cx.notify();
    }

    fn bios_setting(&self, key: &EditKey) -> Option<&crate::uefi::Setting> {
        self.bios_settings
            .as_ref()?
            .iter()
            .find(|s| crate::uefi::edit::key(s) == *key)
    }

    /// Turn a numeric setting's value cell into the text field, holding
    /// its current (or pending) value.
    pub fn begin_numeric_edit(
        &mut self,
        key: EditKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .bios_edits
            .get(&key)
            .copied()
            .or_else(|| self.bios_setting(&key).and_then(|s| s.value))
            .unwrap_or(0);
        self.bios_value_input.update(cx, |state, cx| {
            state.set_value(current.to_string(), window, cx);
            state.focus(window, cx);
        });
        self.bios_numeric_edit = Some(key);
        cx.notify();
    }

    /// Enter in the numeric field: queue the typed value if the form
    /// allows it, otherwise log why and keep the field open.
    pub fn commit_numeric_edit(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.bios_numeric_edit.clone() else {
            return;
        };
        let Some(s) = self.bios_setting(&key).cloned() else {
            return;
        };
        let text = self.bios_value_input.read(cx).value().trim().to_string();
        match crate::uefi::edit::parse_value(&s, &text)
            .and_then(|v| crate::uefi::edit::validate(&s, v).map(|()| v))
        {
            Ok(v) => {
                self.bios_numeric_edit = None;
                self.set_bios_edit(key, v, cx);
            }
            Err(e) => {
                let range = s
                    .range
                    .map(|(min, max, step)| format!(" (range {min}–{max}, step {step})"))
                    .unwrap_or_default();
                self.push_log(format!("{e}{range}"));
                cx.notify();
            }
        }
    }

    /// Save the loaded image with the pending edits as a new file. The
    /// loaded file is never written; the new one is read back before
    /// it's reported saved, and flashed from the Write pane like any
    /// other image.
    pub fn save_bios_image(&mut self, cx: &mut Context<Self>) {
        let Some(image) = self.bios_image.clone() else {
            return;
        };
        let edits: Vec<(crate::uefi::Setting, u64)> = self
            .bios_edits
            .iter()
            .filter_map(|(k, v)| Some((self.bios_setting(k)?.clone(), *v)))
            .collect();
        if edits.is_empty() {
            return;
        }
        let input = self.bios_input_path.clone();
        let default_name = input
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| format!("{}-edited.bin", s.to_string_lossy()))
            .unwrap_or_else(|| "bios-edited.bin".to_string());
        let start_dir = self.prefs.dialog_dir();
        cx.spawn(async move |weak, cx| {
            let mut dialog = rfd::AsyncFileDialog::new().set_file_name(default_name);
            if let Some(dir) = start_dir {
                dialog = dialog.set_directory(dir);
            }
            let Some(handle) = dialog.save_file().await else {
                return;
            };
            let path = handle.path().to_path_buf();
            let n = edits.len();
            let result = cx
                .background_spawn({
                    let path = path.clone();
                    async move {
                        if input.as_ref().and_then(|p| std::fs::canonicalize(p).ok())
                            == std::fs::canonicalize(&path).ok()
                        {
                            return Err("pick a new file — the loaded image is never overwritten"
                                .to_string());
                        }
                        let refs: Vec<(&crate::uefi::Setting, u64)> =
                            edits.iter().map(|(s, v)| (s, *v)).collect();
                        let out = crate::uefi::edit::set_settings(&image, &refs)?;
                        std::fs::write(&path, &out).map_err(|e| e.to_string())?;
                        match std::fs::read(&path) {
                            Ok(back) if back == out => Ok(()),
                            Ok(_) => Err("the saved file didn't read back as written".to_string()),
                            Err(e) => Err(e.to_string()),
                        }
                    }
                })
                .await;
            weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.push_log(format!(
                        "Saved modified BIOS image ({n} change(s)) → {}. Flash it from the \
                         Write pane.",
                        path.display()
                    )),
                    Err(e) => this.push_log(format!("BIOS save failed: {e}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
