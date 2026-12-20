//! Admit only rustflags whose inputs are covered by the request digest.

use super::Unit;

pub(super) fn supported(unit: &Unit) -> bool {
    // Cargo inserts other arguments between these lists. An option in
    // one list must never consume an operand from the other.
    supported_flags(unit.profile.rustflags.iter().map(|flag| flag.as_str()))
        && supported_flags(unit.rustflags.iter().map(String::as_str))
}

fn supported_flags<'a>(mut flags: impl Iterator<Item = &'a str>) -> bool {
    while let Some(flag) = flags.next() {
        let value = if flag == "--cfg" {
            flags.next()
        } else {
            flag.strip_prefix("--cfg=")
        };
        if !value.is_some_and(valid_cfg) {
            return false;
        }
    }
    true
}

fn valid_cfg(value: &str) -> bool {
    // Accept an identifier or a simple quoted value. Leave escape
    // sequences and other Rust syntax to an uncached invocation.
    let name = if let Some((name, literal)) = value.split_once('=') {
        let Some(text) = literal.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
            return false;
        };
        if text.contains(['"', '\\']) || text.contains(char::is_control) {
            return false;
        }
        name
    } else {
        value
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || unicode_ident::is_xid_start(c))
        && chars.all(unicode_ident::is_xid_continue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfg_arguments() {
        for flags in [
            &[][..],
            &["--cfg", "foo", "--cfg=bar", "--cfg", "foo"],
            &[r#"--cfg=feature="a-b""#, "--cfg", r#"linker="a b""#],
        ] {
            assert!(supported_flags(flags.iter().copied()), "{flags:?}");
        }
        for flags in [
            &["--cfg"][..],
            &["--cfg="],
            &["--cfg", "@file"],
            &["--cfg", "--cfg=foo"],
            &["--cfg=key=value"],
            &["--cfg=foo,bar"],
            &["--cfg", "foo\n"],
            &["--cfg=foo", "-L", "path"],
            &["--check-cfg=cfg(foo)"],
            &["--remap-path-prefix=a=b"],
        ] {
            assert!(!supported_flags(flags.iter().copied()), "{flags:?}");
        }
    }
}
