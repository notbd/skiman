//! Upstreams another installer left a record of, which `skiman adopt`
//! names instead of copying the skill in as an own skill (ADR 0014): a
//! skill `npx skills` installed globally (its lock), and a skill folder
//! that is a git clone (its `origin` and `HEAD`). Read-only.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::git;
use crate::source::{UrlKind, check_url};

/// `text` as one shell word: as it is when it holds only characters a
/// shell leaves alone (a URL, a plain path), else quoted.
fn quoted(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "@%+=:,./_~-".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_owned()
    } else {
        crate::project::shell_quote(text)
    }
}

/// What `npx skills` recorded about a skill it installed globally.
pub struct NpxRecord {
    source: String,
    url: Option<String>,
    /// The folder of the skill in the source, without `SKILL.md`; `None`
    /// for the source's top.
    path: Option<String>,
    /// The commit, or else the ref, it was installed at.
    version: Option<String>,
}

impl NpxRecord {
    pub fn describe(&self) -> String {
        let mut text = self.url.clone().unwrap_or_else(|| self.source.clone());
        if let Some(path) = &self.path {
            text.push_str(&format!(" ({path})"));
        }
        text
    }

    /// The `skiman add` command that installs the same skill under `name`:
    /// a GitHub tree URL when the source is on GitHub and the version is
    /// known, else the source with `--ref` (not for a local folder) and,
    /// for a folder below its top, `--skill` with that folder.
    pub fn add_command(&self, name: &str) -> String {
        let url = self.url.as_deref().unwrap_or(&self.source);
        let github = url
            .strip_prefix("https://github.com/")
            .map(|rest| rest.trim_end_matches('/').trim_end_matches(".git"));
        if let (Some(repo), Some(version)) = (github, &self.version) {
            let path = self
                .path
                .as_deref()
                .map(|p| format!("/{p}"))
                .unwrap_or_default();
            return format!(
                "skiman add https://github.com/{repo}/tree/{version}{path} --name {name}"
            );
        }
        let mut command = format!("skiman add {}", quoted(url));
        // A local folder has no versions.
        let local = matches!(check_url(url), Ok(UrlKind::Local));
        if let Some(version) = self.version.as_ref().filter(|_| !local) {
            command.push_str(&format!(" --ref {version}"));
        }
        // A value with `/` names the folder, whatever the skill's own name.
        if let Some(path) = &self.path {
            command.push_str(&format!(" --skill {}", quoted(&format!("{path}/"))));
        }
        command.push_str(&format!(" --name {name}"));
        command
    }
}

/// The record `npx skills` keeps for the global skill `name`: in
/// `$XDG_STATE_HOME/skills/.skill-lock.json` when that variable is set,
/// else in `~/.agents/.skill-lock.json` (where vercel-labs/skills 1.9.1
/// keeps it); both are read, since the variable may differ between the
/// shell that ran `npx skills` and this one. `None` when neither records it.
pub fn npx_record(home: &Path, name: &str) -> Option<NpxRecord> {
    let state = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty());
    let files = state
        .map(|state| PathBuf::from(state).join("skills/.skill-lock.json"))
        .into_iter()
        .chain([home.join(".agents/.skill-lock.json")]);
    files.into_iter().find_map(|file| {
        let lock: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
        let entry = lock.get("skills")?.get(name)?;
        let text = |key: &str| {
            entry
                .get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let path = text("skillPath")
            .map(|p| {
                p.trim_end_matches("SKILL.md")
                    .trim_end_matches('/')
                    .to_owned()
            })
            .filter(|p| !p.is_empty());
        Some(NpxRecord {
            source: text("source")?,
            url: text("sourceUrl"),
            path,
            version: text("commit").or_else(|| text("ref")),
        })
    })
}

/// A git clone at the top of a skill folder.
pub struct Clone {
    pub url: String,
    pub commit: String,
}

impl Clone {
    /// `skiman add <url> --ref <commit> --name <name>`: the clone's commit,
    /// installed under the entry's name, whatever its `SKILL.md` says. A
    /// local folder has no versions, so it gets no `--ref`.
    pub fn add_command(&self, name: &str) -> String {
        match check_url(&self.url) {
            Ok(UrlKind::Local) => format!("skiman add {} --name {name}", quoted(&self.url)),
            _ => format!(
                "skiman add {} --ref {} --name {name}",
                self.url, self.commit
            ),
        }
    }
}

/// The `origin` and `HEAD` of the git clone whose top is `folder`; `None`
/// when `folder` holds no `.git`, has no `origin`, or git cannot tell.
pub fn clone_of(folder: &Path) -> Option<Clone> {
    std::fs::symlink_metadata(folder.join(".git")).ok()?;
    let query = |args: &[&str]| {
        let mut cmd = git::query_command(folder);
        cmd.args(args);
        let out = cmd.output().ok().filter(|o| o.status.success())?;
        let text = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        (!text.is_empty()).then_some(text)
    };
    let top = query(&["rev-parse", "--show-toplevel"])?;
    if Path::new(&top).canonicalize().ok().as_deref() != Some(folder) {
        return None;
    }
    Some(Clone {
        url: query(&["config", "--get", "remote.origin.url"])?,
        commit: query(&["rev-parse", "HEAD"])?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn npx(url: &str, path: Option<&str>, version: Option<&str>) -> NpxRecord {
        NpxRecord {
            source: "acme/skills".to_owned(),
            url: Some(url.to_owned()),
            path: path.map(str::to_owned),
            version: version.map(str::to_owned),
        }
    }

    #[test]
    fn the_add_command_for_an_npx_install_installs_the_same_folder_at_the_same_version() {
        let github = "https://github.com/acme/skills.git";
        let other = "https://git.example.com/acme/skills.git";
        for (record, command) in [
            (
                npx(github, Some("skills/web"), Some("abc")),
                "skiman add https://github.com/acme/skills/tree/abc/skills/web --name web",
            ),
            (
                npx(github, None, Some("abc")),
                "skiman add https://github.com/acme/skills/tree/abc --name web",
            ),
            (
                npx(github, Some("skills/web"), None),
                "skiman add https://github.com/acme/skills.git --skill skills/web/ --name web",
            ),
            (
                npx(other, Some("skills/web"), Some("abc")),
                "skiman add https://git.example.com/acme/skills.git --ref abc --skill skills/web/ --name web",
            ),
            (
                npx("/Users/me/src/skills", Some("skills/web"), Some("abc")),
                "skiman add /Users/me/src/skills --skill skills/web/ --name web",
            ),
        ] {
            assert_eq!(record.add_command("web"), command);
        }
        assert_eq!(npx(github, None, None).describe(), github);
        assert_eq!(quoted("/Users/me/my skills"), "'/Users/me/my skills'");
    }
}
