//! Read-only local adapters. Metadata can filter a skill out of the catalog
//! but cannot install a package, inject environment variables or grant tools.
use super::{bad, Fm, PErr, HERMES_ANNOTATIONS, KNOWN_FIELDS};
use crate::markdown_definitions::front_matter::{parse_yaml, Mapping, Node};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SkillFormat {
    #[default]
    Portable,
    OpenClaw,
    Hermes,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Availability {
    /// Names only, deliberately independent of secret-bearing provider
    /// environments and external OpenClaw/Hermes configuration files.
    binaries: BTreeSet<String>,
    environment_variables: BTreeSet<String>,
    enabled_config: BTreeSet<String>,
    tools: BTreeSet<String>,
    toolsets: BTreeSet<String>,
    apps: BTreeSet<String>,
    environments: BTreeSet<String>,
    session_platform: Option<String>,
}

const OPENCLAW: &[&str] = &[
    "homepage",
    "user-invocable",
    "disable-model-invocation",
    "command-dispatch",
    "command-tool",
    "command-arg-mode",
];

const HERMES: &[&str] = &[
    "authors",
    "category",
    "deps",
    "dependencies",
    "environments",
    "prerequisites",
    "requires",
    "required_commands",
    "required_environment_variables",
    "required_credential_files",
    "requires_apps",
    "setup",
    "title",
    "toolsets",
    "triggers",
    "when_to_use",
    "when_not_to_use",
];

fn scalar(value: &Node) -> Result<&str, PErr> {
    value.as_str().ok_or_else(|| bad("expected a YAML string"))
}

fn flag(fields: &Mapping, key: &str, default: bool) -> Result<bool, PErr> {
    match fields.get(key) {
        None => Ok(default),
        Some(Node::True) => Ok(true),
        Some(Node::False) => Ok(false),
        // OpenClaw parses the two invocation switches as text. The nested
        // metadata.openclaw.always gate requires a real boolean.
        Some(Node::Text(value))
            if matches!(key, "user-invocable" | "disable-model-invocation")
                && !value.chars().any(char::is_control) =>
        {
            match value.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => Ok(true),
                "false" | "no" | "off" | "0" => Ok(false),
                _ => Err(bad(format!("expected boolean for {key}"))),
            }
        }
        _ => Err(bad(format!("expected boolean for {key}"))),
    }
}

fn names<'a>(fields: &'a Mapping, key: &str) -> Result<Vec<&'a str>, PErr> {
    let list = match fields.get(key) {
        Some(Node::Text(s)) => vec![s.as_str()],
        Some(Node::Sequence(values)) => values.iter().map(scalar).collect::<Result<_, _>>()?,
        None => vec![],
        _ => return Err(bad(format!("expected names for {key}"))),
    };
    checked_names(list, key)
}

const MAX_NAMES: usize = 128;

/// OpenClaw splits only scalar requirements. Array elements are already
/// individual names. Keep the same size and malformed-entry checks for both.
fn openclaw_names<'a>(fields: &'a Mapping, key: &str) -> Result<Vec<&'a str>, PErr> {
    let list = match fields.get(key) {
        Some(Node::Text(s)) => checked_names(s.split(',').take(MAX_NAMES + 1).collect(), key)?,
        _ => names(fields, key)?,
    };
    Ok(list.into_iter().map(str::trim).collect())
}

fn checked_names<'a>(list: Vec<&'a str>, key: &str) -> Result<Vec<&'a str>, PErr> {
    if list.len() > MAX_NAMES
        || list.iter().any(|name| {
            name.len() > 1024 || name.trim().is_empty() || name.chars().any(char::is_control)
        })
    {
        return Err(bad(format!("invalid name in {key}")));
    }
    Ok(list)
}

fn mapping<'a>(fields: &'a Mapping, key: &str, empty: &'a Mapping) -> Result<&'a Mapping, PErr> {
    match fields.get(key) {
        Some(Node::Mapping(map)) => Ok(map),
        None => Ok(empty),
        _ => Err(bad(format!("expected mapping for {key}"))),
    }
}

fn platform(list: &[&str]) -> Result<(), PErr> {
    if list.is_empty()
        || list.iter().any(|name| {
            let os = name.trim().to_ascii_lowercase();
            os == std::env::consts::OS || (os == "darwin" && cfg!(target_os = "macos"))
        })
    {
        return Ok(());
    }
    Err((
        "platform_unavailable",
        "skill does not support the local platform".into(),
    ))
}

impl Availability {
    fn binary(&self, name: &str) -> bool {
        // Only test executable basenames. Never run a dependency or look up
        // absolute or relative paths supplied in SKILL.md.
        if matches!(name, "" | "." | "..")
            || name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
        {
            return false;
        }
        if self.binaries.contains(name) {
            return true;
        }
        std::env::var_os("PATH").is_some_and(|paths| {
            std::env::split_paths(&paths)
                .filter(|dir| dir.is_absolute())
                .any(|dir| {
                    dir.join(name)
                        .metadata()
                        .is_ok_and(|md| md.is_file() && md.permissions().mode() & 0o111 != 0)
                })
        })
    }

    fn openclaw(&self, fields: &Mapping, metadata: &Mapping) -> Result<(bool, bool), PErr> {
        // A native dispatch is an instruction to bypass the model. Never
        // silently reinterpret such a command as a conventional skill.
        if OPENCLAW
            .iter()
            .any(|key| key.starts_with("command-") && fields.contains_key(*key))
        {
            return Err((
                "unsupported_dispatch",
                "direct command dispatch is unavailable".into(),
            ));
        }
        let user = flag(fields, "user-invocable", true)?;
        let model = !flag(fields, "disable-model-invocation", false)?;
        let empty = Mapping::new();
        let options = mapping(metadata, "openclaw", &empty)?;
        if options.keys().any(|k| {
            !matches!(
                k.as_str(),
                "os" | "always"
                    | "requires"
                    | "primaryEnv"
                    | "skillKey"
                    | "emoji"
                    | "homepage"
                    | "install"
            )
        }) {
            return Err(bad("unsupported OpenClaw metadata field"));
        }
        platform(&openclaw_names(options, "os")?)?;
        if !flag(options, "always", false)? {
            let requires = mapping(options, "requires", &empty)?;
            let any = openclaw_names(requires, "anyBins")?;
            if requires
                .keys()
                .any(|k| !matches!(k.as_str(), "bins" | "anyBins" | "env" | "config"))
                || !openclaw_names(requires, "bins")?
                    .iter()
                    .all(|b| self.binary(b))
                || (!any.is_empty() && !any.iter().any(|b| self.binary(b)))
                || !openclaw_names(requires, "env")?
                    .iter()
                    .all(|v| self.environment_variables.contains(*v))
                || !openclaw_names(requires, "config")?
                    .iter()
                    .all(|k| self.enabled_config.contains(*k))
            {
                return Err((
                    "missing_requirements",
                    "OpenClaw skill requirements are unavailable".into(),
                ));
            }
        }
        Ok((user, model))
    }

    fn hermes(&self, fields: &Mapping, metadata: &Mapping) -> Result<(bool, bool), PErr> {
        platform(&names(fields, "platforms")?)?;
        let empty = Mapping::new();
        let conditions = mapping(metadata, "hermes", &empty)?;
        let environments = names(fields, "environments")?;
        let platforms = names(conditions, "session_platforms")?;
        // Hermes treats environment and tool conditions as offer filters.
        // The operator can still load the skill explicitly for one turn.
        // Only environment and session tags are case insensitive. Other
        // names retain their case when trimming frontmatter whitespace.
        let offer = (environments.is_empty()
            || environments.iter().any(|v| {
                self.environments
                    .iter()
                    .any(|s| v.trim().eq_ignore_ascii_case(s))
            }))
            && (platforms.is_empty()
                || self.session_platform.as_ref().is_none_or(|s| {
                    platforms
                        .iter()
                        .any(|v| v.trim().eq_ignore_ascii_case(s.trim()))
                }))
            && names(fields, "requires_apps")?
                .iter()
                .all(|a| self.apps.contains(a.trim()))
            && names(fields, "requires_toolsets")?
                .iter()
                .all(|s| self.toolsets.contains(s.trim()))
            && names(conditions, "requires_toolsets")?
                .iter()
                .all(|s| self.toolsets.contains(s.trim()))
            && names(conditions, "requires_tools")?
                .iter()
                .all(|s| self.tools.contains(s.trim()))
            && !names(conditions, "fallback_for_tools")?
                .iter()
                .any(|s| self.tools.contains(s.trim()))
            && !names(conditions, "fallback_for_toolsets")?
                .iter()
                .any(|s| self.toolsets.contains(s.trim()));
        Ok((true, offer))
    }
}

pub(super) fn parse(
    raw: &str,
    dir: &str,
    format: SkillFormat,
    available: &Availability,
) -> Result<Fm, PErr> {
    let fields = if format == SkillFormat::OpenClaw {
        super::openclaw_metadata::parse(raw)
    } else {
        parse_yaml(raw)
    }
    .map_err(|_| {
        bad("expected one YAML mapping without duplicates, anchors, aliases, tags or merge keys")
    })?;
    let supported = |key: &str| match format {
        SkillFormat::OpenClaw => OPENCLAW.contains(&key),
        SkillFormat::Hermes => HERMES_ANNOTATIONS.contains(&key) || HERMES.contains(&key),
        SkillFormat::Portable => false,
    };
    if fields
        .keys()
        .any(|key| !KNOWN_FIELDS.contains(&key.as_str()) && !supported(key))
    {
        return Err((
            "unknown_field",
            "unsupported field for the selected skill format".into(),
        ));
    }
    let empty = Mapping::new();
    let meta = mapping(&fields, "metadata", &empty)?;
    let (user_invocable, model_invocable) = match format {
        SkillFormat::OpenClaw => available.openclaw(&fields, meta)?,
        SkillFormat::Hermes => available.hermes(&fields, meta)?,
        SkillFormat::Portable => unreachable!("portable frontmatter has a separate parser"),
    };
    if !user_invocable && !model_invocable {
        return Err((
            "not_invocable",
            "skill is disabled for user and model invocation".into(),
        ));
    }
    let mut metadata = BTreeMap::new();
    for (key, value) in meta {
        if matches!(
            (format, key.as_str()),
            (SkillFormat::OpenClaw, "openclaw") | (SkillFormat::Hermes, "hermes")
        ) {
            continue;
        }
        metadata.insert(key.clone(), scalar(value)?.to_owned());
    }
    let text = |key| {
        fields
            .get(key)
            .map(|n| scalar(n).map(str::to_owned))
            .transpose()
    };
    Ok(Fm {
        name: Some(text("name")?.unwrap_or_else(|| dir.to_owned())),
        description: text("description")?,
        license: text("license")?,
        compatibility: text("compatibility")?,
        allowed_tools: fields
            .contains_key("allowed-tools")
            .then(|| names(&fields, "allowed-tools").map(|ns| ns.join(" ")))
            .transpose()?,
        metadata,
        user_invocable,
        model_invocable,
    })
}

pub(super) fn excluded(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_none_or(|s| {
        s.starts_with('.')
            || s.chars().any(char::is_control)
            || matches!(s, "node_modules" | "__pycache__" | "site-packages" | "venv")
    })
}
