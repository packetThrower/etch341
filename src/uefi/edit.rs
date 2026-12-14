//! Setup-setting edits: check a new value against the setting's form,
//! then write it into every live NVRAM copy of its variable. Works on a
//! copy of the image; the caller saves it as a new file.

use super::{Setting, ifr::QKind, nvram};

/// Identifies the variable bytes behind a setting. One question can
/// show on several menu pages; it is one edit.
pub type EditKey = (String, u16, u8);

pub fn key(s: &Setting) -> EditKey {
    (s.varstore.clone(), s.offset, s.width)
}

/// Whether the GUI/CLI can change this setting: a scalar kind whose
/// variable was found in NVRAM.
pub fn editable(s: &Setting) -> bool {
    s.value.is_some() && matches!(s.kind, QKind::OneOf | QKind::CheckBox | QKind::Numeric)
}

/// Parse a value for `s`: one of its option labels, a checkbox word,
/// or a number (decimal or 0x hex).
pub fn parse_value(s: &Setting, text: &str) -> Result<u64, String> {
    if let Some((v, _)) = s.options.iter().find(|(_, l)| l.eq_ignore_ascii_case(text)) {
        return Ok(*v);
    }
    if s.kind == QKind::CheckBox {
        match text.to_ascii_lowercase().as_str() {
            "enabled" | "on" | "true" => return Ok(1),
            "disabled" | "off" | "false" => return Ok(0),
            _ => {}
        }
    }
    let n = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    };
    n.map_err(|_| {
        let opts: Vec<&str> = s.options.iter().map(|(_, l)| l.as_str()).collect();
        if opts.is_empty() {
            format!("{}: {text} isn't a number", s.name)
        } else {
            format!("{}: {text} isn't one of: {}", s.name, opts.join(", "))
        }
    })
}

/// Check `value` is one the setting's form allows.
pub fn validate(s: &Setting, value: u64) -> Result<(), String> {
    if s.width < 8 && value >> (8 * s.width as u32) != 0 {
        return Err(format!(
            "{}: {value} doesn't fit in {} byte(s)",
            s.name, s.width
        ));
    }
    let ok = match s.kind {
        QKind::OneOf => s.options.iter().any(|(v, _)| *v == value),
        QKind::CheckBox => value <= 1,
        QKind::Numeric => match s.range {
            Some((min, max, step)) => {
                (min..=max).contains(&value) && (step <= 1 || (value - min).is_multiple_of(step))
            }
            None => true,
        },
        QKind::String | QKind::OrderedList => {
            return Err(format!(
                "{}: text and ordered-list settings can't be edited",
                s.name
            ));
        }
    };
    if ok {
        Ok(())
    } else {
        Err(format!("{}: {value} isn't an allowed value", s.name))
    }
}

/// Apply `edits` to a copy of `image` and read every one back. Fails
/// with no output if any edit is invalid or its variable isn't there.
pub fn set_settings(image: &[u8], edits: &[(&Setting, u64)]) -> Result<Vec<u8>, String> {
    let mut out = image.to_vec();
    for &(s, v) in edits {
        validate(s, v)?;
        let targets = nvram::edit_targets(image, &s.varstore);
        if targets.is_empty() {
            return Err(format!(
                "{}: variable {} isn't in the image's NVRAM",
                s.name, s.varstore
            ));
        }
        for t in &targets {
            nvram::write(&mut out, t, s.offset as usize, s.width, v)
                .map_err(|e| format!("{}: {e}", s.name))?;
        }
    }
    let vars = nvram::parse(&out);
    for &(s, v) in edits {
        let got = vars
            .get(&s.varstore)
            .and_then(|d| nvram::read_at(d, s.offset as usize, s.width));
        if got != Some(v) {
            return Err(format!("{}: read back {got:?} after writing {v}", s.name));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setting(kind: QKind) -> Setting {
        Setting {
            name: "Test".into(),
            help: String::new(),
            form: String::new(),
            formset: String::new(),
            varstore: "Setup".into(),
            offset: 1,
            width: 1,
            kind,
            options: vec![
                (0, "Disabled".into()),
                (1, "Enabled".into()),
                (3, "Auto".into()),
            ],
            value: Some(0),
            value_label: None,
            default_value: None,
            default_label: None,
            changed: None,
            range: Some((10, 50, 5)),
            conditional: false,
        }
    }

    #[test]
    fn validates_by_kind() {
        let one_of = setting(QKind::OneOf);
        assert!(validate(&one_of, 3).is_ok());
        assert!(validate(&one_of, 2).is_err());
        assert!(validate(&one_of, 0x100).is_err()); // too wide

        let check = setting(QKind::CheckBox);
        assert!(validate(&check, 1).is_ok());
        assert!(validate(&check, 2).is_err());

        let num = setting(QKind::Numeric);
        assert!(validate(&num, 25).is_ok());
        assert!(validate(&num, 27).is_err()); // off step
        assert!(validate(&num, 55).is_err()); // past max

        assert!(validate(&setting(QKind::String), 0).is_err());
    }

    /// One AMI NVAR store: `Setup` = [0xAA, 0x00, 0xBB] plus padding
    /// entries so the scanner accepts the run.
    fn image() -> Vec<u8> {
        let mut img = Vec::new();
        for (i, (name, data)) in [("Setup", &[0xAA, 0x00, 0xBB][..])]
            .into_iter()
            .chain((0..8).map(|_| ("Pad", &[0u8][..])))
            .enumerate()
        {
            let name = if i == 0 {
                name.to_string()
            } else {
                format!("{name}{i}")
            };
            let mut e = b"NVAR".to_vec();
            e.extend_from_slice(&[0, 0, 0xFF, 0xFF, 0xFF, 0x82, 0]); // size, next, attrs, guid idx
            e.extend_from_slice(name.as_bytes());
            e.push(0);
            e.extend_from_slice(data);
            let len = e.len() as u16;
            e[4..6].copy_from_slice(&len.to_le_bytes());
            img.extend_from_slice(&e);
        }
        img
    }

    #[test]
    fn set_settings_writes_only_the_setting_bytes() {
        let img = image();
        let s = setting(QKind::OneOf);
        let out = set_settings(&img, &[(&s, 3)]).unwrap();
        assert_eq!(nvram::parse(&out)["Setup"], vec![0xAA, 0x03, 0xBB]);
        let changed: Vec<usize> = (0..img.len()).filter(|&i| img[i] != out[i]).collect();
        assert_eq!(changed.len(), 1);
    }

    #[test]
    fn set_settings_fails_closed() {
        let img = image();
        let s = setting(QKind::OneOf);
        assert!(set_settings(&img, &[(&s, 2)]).is_err());
        let mut missing = setting(QKind::OneOf);
        missing.varstore = "Nope".into();
        assert!(set_settings(&img, &[(&missing, 1)]).is_err());
    }
}
