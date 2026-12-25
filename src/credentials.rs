//! Read only the DeepSeek key, following deepseek-harness's lookup order.
//! Never source dotenv as shell code or import other settings from these files.
use std::{env, fs, path::Path};

use serde::Deserialize;
use zeroize::Zeroizing;

pub const NAME: &str = "DEEPSEEK_API_KEY";
// A fixed name avoids setting arbitrary environment variables from a provider's config.
pub const OVERRIDE: &str = "TSH_DEEPSEEK_API_KEY";
pub type Secret = Zeroizing<String>;

pub fn key(value: &str) -> Option<Secret> {
    let value = value.trim();
    (!value.is_empty() && !value.contains(char::is_control)).then(|| Secret::new(value.to_owned()))
}

pub fn discover(cwd: &Path) -> Option<Secret> {
    let home = env::var_os("DSH_HOME")
        .filter(|s| !s.to_string_lossy().trim().is_empty())
        .map(|p| cwd.join(p))
        .or_else(|| env::home_dir().map(|p| p.join(".dsh")));
    let inherited = env::var(NAME).ok().map(Secret::new);
    resolve(
        cwd,
        home.as_deref(),
        inherited.as_deref().map(String::as_str),
    )
}

fn resolve(cwd: &Path, home: Option<&Path>, inherited: Option<&str>) -> Option<Secret> {
    home.and_then(|p| stored(&p.join(".credentials.yaml")))
        .or_else(|| inherited.and_then(key))
        .or_else(|| dotenv(&cwd.join(".env")))
        .or_else(|| home.and_then(|p| dotenv(&p.join(".env"))))
}

fn read(path: &Path, private: bool) -> Option<Secret> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
        return None;
    }
    #[cfg(unix)]
    if private && std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o077 != 0 {
        return None;
    }
    #[cfg(not(unix))]
    let _ = private;
    fs::read_to_string(path).ok().map(Secret::new)
}

fn stored(path: &Path) -> Option<Secret> {
    #[derive(Deserialize)]
    struct Store {
        version: u32,
        refs: Refs,
    }
    #[derive(Deserialize)]
    struct Refs {
        #[serde(rename = "DEEPSEEK_API_KEY")]
        value: String,
    }
    let text = read(path, true)?;
    // A YAML parse error can contain secret text. Never forward it to the UI.
    let store: Store = serde_yaml_ng::from_str(&text).ok()?;
    let value = Secret::new(store.refs.value);
    if store.version == 1 {
        key(&value)
    } else {
        None
    }
}

fn dotenv(path: &Path) -> Option<Secret> {
    let contents = read(path, false)?;
    for line in contents.trim_start_matches('\u{feff}').lines().rev() {
        let line = line.trim_start();
        let line = line
            .strip_prefix("export")
            .filter(|s| s.starts_with(char::is_whitespace))
            .unwrap_or(line)
            .trim_start();
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim_end();
        if name != NAME && !(cfg!(windows) && name.eq_ignore_ascii_case(NAME)) {
            continue;
        }
        let value = value.trim_start();
        let value = match value.chars().next() {
            Some(quote @ ('\'' | '"' | '`')) => value[1..].split_once(quote)?.0,
            _ => value.split('#').next()?,
        };
        return key(value);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_harness_order_and_reads_only_the_requested_reference() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let lookup = |value| resolve(cwd.path(), Some(home.path()), value);
        assert!(lookup(None).is_none());
        fs::write(home.path().join(".env"), "DEEPSEEK_API_KEY=home # default").unwrap();
        assert_eq!(lookup(None).unwrap().as_str(), "home");
        fs::write(
            cwd.path().join(".env"),
            "OTHER=irrelevant\nexport DEEPSEEK_API_KEY = 'project#key' # comment\n",
        )
        .unwrap();
        assert_eq!(lookup(None).unwrap().as_str(), "project#key");
        assert_eq!(lookup(Some("process")).unwrap().as_str(), "process");
        let file = home.path().join(".credentials.yaml");
        fs::write(
            &file,
            "version: 1\nrefs:\n  DEEPSEEK_API_KEY: \"saved\"\n  OTHER_KEY: ignored\nrecords: {}\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(lookup(Some("process")).unwrap().as_str(), "process");
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(lookup(Some("process")).unwrap().as_str(), "saved");
        fs::write(
            &file,
            "version: 1\nrecords:\n  DEEPSEEK_API_KEY: unrelated\n",
        )
        .unwrap();
        assert_eq!(lookup(Some(" ")).unwrap().as_str(), "project#key");
        fs::write(file, "version: [invalid").unwrap();
        assert_eq!(lookup(None).unwrap().as_str(), "project#key");
    }
}
