use anyhow::{bail, Result};
use ratatui::style::Color;

struct Machine {
    id: &'static str,
    label: &'static str,
    tag: &'static str,
    color: Color,
    aliases: &'static [&'static str],
}

const MACHINES: &[Machine] = &[
    Machine {
        id: "mbp",
        label: "mbp · mondrio",
        tag: "[mondrio]",
        color: Color::LightGreen,
        aliases: &[
            "mbp",
            "macbook pro",
            "carloss-macbook-pro",
            "carraesmb",
            "Carlos’s MacBook Pro",
        ],
    },
    Machine {
        id: "mac",
        label: "mac · limit",
        tag: "[limit]",
        color: Color::LightMagenta,
        aliases: &["mac", "macbook air", "carloss-macbook-air"],
    },
    Machine {
        id: "zapsign",
        label: "zapsign",
        tag: "[zapsign]",
        color: Color::LightBlue,
        aliases: &["zapsign"],
    },
    Machine {
        id: "carraes",
        label: "carraes",
        tag: "[carraes]",
        color: Color::White,
        aliases: &["carraes", "archlinux", "arch"],
    },
];

/// Lowercase, drop an optional `.local`, and keep only letters and digits, so
/// `Carlos’s MacBook Pro`, `carloss-macbook-pro.local` and `macbook pro` collapse alike.
fn normalize(raw: &str) -> String {
    let lower = raw.trim().to_lowercase();
    let host = lower.strip_suffix(".local").unwrap_or(&lower);
    host.chars().filter(|c| c.is_alphanumeric()).collect()
}

fn lookup(raw: &str) -> Option<&'static Machine> {
    let key = normalize(raw);
    if key.is_empty() {
        return None;
    }
    MACHINES
        .iter()
        .find(|m| m.aliases.iter().any(|a| normalize(a) == key))
}

/// The friendly label for a stored `source_host`; unknown hosts display as stored.
pub fn label(source_host: &str) -> &str {
    lookup(source_host).map_or(source_host, |m| m.label)
}

/// The short list tag and its fixed color for a stored `source_host`; `None` for unknown hosts.
pub fn tag(source_host: &str) -> Option<(&'static str, Color)> {
    lookup(source_host).map(|m| (m.tag, m.color))
}

pub struct Sources {
    pub explicit: Option<String>,
    pub lam_machine: Option<String>,
    pub hostname: Option<String>,
}

pub fn pick(s: Sources) -> Result<&'static str> {
    let clean = |s: Option<String>| s.filter(|s| !s.trim().is_empty());
    let (raw, from) = match (clean(s.explicit), clean(s.lam_machine), clean(s.hostname)) {
        (Some(raw), _, _) => (raw, "--machine"),
        (None, Some(raw), _) => (raw, "LAM_MACHINE"),
        (None, None, Some(raw)) => (raw, "hostname"),
        (None, None, None) => (String::new(), "hostname"),
    };
    if let Some(m) = lookup(&raw) {
        return Ok(m.id);
    }
    let ids = MACHINES.iter().map(|m| m.id).collect::<Vec<_>>().join(", ");
    bail!(
        "unknown machine {raw:?} (from {from}); known machines: {ids}.\n\
         Pass --machine <id> (or set LAM_MACHINE) to say where this lam comes from."
    )
}

pub fn resolve(explicit: Option<String>) -> Result<&'static str> {
    pick(Sources {
        explicit,
        lam_machine: std::env::var("LAM_MACHINE").ok(),
        hostname: hostname::get()
            .ok()
            .map(|h| h.to_string_lossy().into_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(h: &str) -> Result<&'static str> {
        pick(Sources {
            explicit: None,
            lam_machine: None,
            hostname: Some(h.into()),
        })
    }

    #[test]
    fn every_alias_and_hostname_maps_to_its_id() {
        let cases = [
            ("mbp", "mbp"),
            ("macbook pro", "mbp"),
            ("MacBookPro", "mbp"),
            ("carloss-macbook-pro", "mbp"),
            ("Carloss-MacBook-Pro.local", "mbp"),
            ("carraesmb", "mbp"),
            ("Carlos’s MacBook Pro", "mbp"),
            ("Carlos's MacBook Pro", "mbp"),
            ("mac", "mac"),
            ("MacBook Air", "mac"),
            ("macbookair", "mac"),
            ("carloss-macbook-air", "mac"),
            ("Carloss-MacBook-Air.local", "mac"),
            ("zapsign", "zapsign"),
            ("ZapSign.local", "zapsign"),
            ("carraes", "carraes"),
            ("archlinux", "carraes"),
            ("arch", "carraes"),
        ];
        for (raw, id) in cases {
            assert_eq!(host(raw).unwrap(), id, "{raw}");
        }
    }

    #[test]
    fn unknown_host_fails_with_the_ids_and_the_flag() {
        let err = host("buildbox").unwrap_err().to_string();
        for want in ["buildbox", "mbp", "mac", "zapsign", "carraes", "--machine"] {
            assert!(err.contains(want), "{err}");
        }
        assert!(host("").is_err());
    }

    #[test]
    fn precedence_is_flag_then_env_then_hostname() {
        let pick3 = |e: Option<&str>, env: Option<&str>, h: Option<&str>| {
            pick(Sources {
                explicit: e.map(String::from),
                lam_machine: env.map(String::from),
                hostname: h.map(String::from),
            })
        };
        assert_eq!(pick3(Some("mac"), None, Some("archlinux")).unwrap(), "mac");
        assert_eq!(
            pick3(None, Some("zapsign"), Some("archlinux")).unwrap(),
            "zapsign"
        );
        assert_eq!(
            pick3(Some("mbp"), Some("zapsign"), Some("archlinux")).unwrap(),
            "mbp"
        );
        assert_eq!(
            pick3(Some(" "), Some(""), Some("archlinux")).unwrap(),
            "carraes"
        );
        assert!(pick3(Some("nope"), None, Some("archlinux")).is_err());
    }

    #[test]
    fn labels_are_friendly_and_unknown_hosts_display_as_stored() {
        assert_eq!(label("mbp"), "mbp · mondrio");
        assert_eq!(label("Carloss-MacBook-Pro.local"), "mbp · mondrio");
        assert_eq!(label("mac"), "mac · limit");
        assert_eq!(label("zapsign"), "zapsign");
        assert_eq!(label("archlinux"), "carraes");
        assert_eq!(label("old-box"), "old-box");
        assert_eq!(label(""), "");
    }

    #[test]
    fn tags_have_one_fixed_color_per_machine_including_old_hostnames() {
        let cases = [
            ("mbp", "[mondrio]", Color::LightGreen),
            ("Carloss-MacBook-Pro.local", "[mondrio]", Color::LightGreen),
            ("mac", "[limit]", Color::LightMagenta),
            ("Carloss-MacBook-Air.local", "[limit]", Color::LightMagenta),
            ("zapsign", "[zapsign]", Color::LightBlue),
            ("carraes", "[carraes]", Color::White),
            ("archlinux", "[carraes]", Color::White),
        ];
        for (raw, want, color) in cases {
            assert_eq!(tag(raw), Some((want, color)), "{raw}");
        }
        assert_eq!(tag("old-box"), None);
        assert_eq!(tag(""), None);
    }
}
