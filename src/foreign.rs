//! The foreign skills on this machine and what `skiman adopt` does with
//! each (ADR 0014). [`Plan::make`] reads every tool directory and extra
//! skill directory of the installed tools and decides, first for each
//! entry, then for each name; it writes nothing. `adopt` shows the plan,
//! makes it again under the canon lock, refuses when the two differ, and
//! carries it out.
//!
//! Per entry: skiman's own entries, managed-elsewhere ones and names
//! starting with `.` are not looked at; an equivalent link
//! ([`sync::is_equivalent`]) is left without a word; an entry that is or
//! leads into a registered linked folder or the canon, or that holds or
//! leads to a third-party skill's local source, is left with a reason; a
//! link whose target is missing under `HOME` is dangling and goes to a
//! backup. Every other skill folder, or link to one, goes on to its name.
//!
//! Per name, the first that fits: a canon or linked skill of that name
//! makes each entry with its content a duplicate (to a backup) and leaves
//! one with other content; copies that differ are left; links that all
//! name one folder kept outside the read directories register it as a
//! linked folder (the links stay, as equivalent links); a copy that is a
//! git clone or that `npx skills` recorded is left with the commands that
//! track its upstream; anything else is copied into the canon as an own
//! skill. Whatever is left is reported; `--from` picks one copy.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::canon::Canon;
use crate::failure::Failure;
use crate::fsutil::absolute_lexical;
use crate::git;
use crate::layout::skill_path;
use crate::linked::path::{Stop, resolve};
use crate::linked::{self, Linked, State};
use crate::manifest::{self, Manifest};
use crate::move_order::{self, Passing};
use crate::names;
use crate::ownership::{Entry, Ownership};
use crate::paths::Paths;
use crate::project::root;
use crate::rules::{self, Scope};
use crate::skill_md::SkillMd;
use crate::snapshot::{Snapshot, SnapshotFile};
use crate::source::{UrlKind, check_url};
use crate::sync;
use crate::tools::AgentTool;
use crate::tree::WorkingTree;
use crate::upstream;

/// What the user asked `adopt` for.
#[derive(Debug, Clone, Default)]
pub struct Request {
    /// The names to adopt; empty for every foreign skill and dangling link.
    pub names: Vec<String>,
    /// The copy to keep of the one name given.
    pub from: Option<From>,
    /// Where own skills go: `skills/<group>/<name>`.
    pub group: Option<String>,
    /// Copy every named skill in as an own skill, even one kept elsewhere
    /// or one whose upstream is known.
    pub copy: bool,
}

/// The copy `--from` picks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum From {
    /// The copy in this agent tool's directories.
    Tool(&'static str),
    /// The entry at this path, or the canon's skill folder (keep the canon's).
    Path(PathBuf),
}

/// What one `adopt` run does, in the order it does it. Two plans compare
/// equal when the run would do the same.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Own skills copied into the canon.
    pub copies: Vec<Copy>,
    /// Linked folders registered.
    pub registrations: Vec<Registration>,
    /// Entries moved to the backup, in [`move_order`].
    pub moves: Vec<Move>,
    /// What stays as it is, with why: reported, exit 3.
    pub left: Vec<Left>,
}

/// An own skill copied into the canon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub name: String,
    /// `skills/[<group>/]<name>`.
    pub skill: String,
    /// The entry it is copied from, as shown.
    pub from: PathBuf,
    /// The copy: the entry's content with the `name` line set to `name`.
    pub files: Vec<SnapshotFile>,
}

/// A linked folder registered as `[linked.<id>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub id: String,
    /// The folder's path, as `skiman.toml` records it (`~/...` under HOME).
    pub written: String,
    /// The path itself.
    pub path: PathBuf,
    /// The skills it holds that this run brings in.
    pub names: Vec<String>,
}

/// An entry moved to the backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    /// As shown: in its directory as the tool names it.
    pub path: PathBuf,
    /// The realpath of its directory plus its name: what is moved.
    pub real: PathBuf,
    /// Where it goes, relative to the backup folder.
    pub backup: PathBuf,
    pub why: Why,
    /// What it was when the plan read it; it moves only while it still is.
    pub was: Was,
    /// The device and inode of the folder it is in: it moves only while
    /// that folder is still the one the plan read, so a directory replaced
    /// by a link meanwhile (into a linked folder, say) moves nothing.
    pub dir: (u64, u64),
    resolution: Vec<PathBuf>,
}

impl Passing for Move {
    fn real(&self) -> &Path {
        &self.real
    }

    fn resolution(&self) -> &[PathBuf] {
        &self.resolution
    }
}

/// Why an entry moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// It holds what the skill of this name in the canon or a linked folder
    /// holds; `disabled` when that skill is `enabled = false`, so no link
    /// takes the entry's place.
    Duplicate { name: String, disabled: bool },
    /// It is copied into the canon as this own skill.
    Copied(String),
    /// Another copy of this skill was picked with `--from`.
    NotPicked(String),
    /// A link whose target is missing.
    Dangling,
    /// What a move to a backup on another filesystem left when it was cut
    /// short; moving it again finishes the move.
    CutShort,
}

/// What an entry was when the plan read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Was {
    /// A link with this target, as written.
    Link(PathBuf),
    /// A folder holding these files (as [`read_copy`] reads them).
    Folder(Vec<SnapshotFile>),
    /// A cut-short move.
    CutShort,
}

/// Something `adopt` leaves as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    pub path: PathBuf,
    pub why: String,
}

/// One directory `adopt` reads.
struct Dir {
    tool: &'static AgentTool,
    /// As the tool names it.
    shown: PathBuf,
    /// Its realpath.
    real: PathBuf,
}

/// One entry that goes on to its name.
struct Seen {
    path: PathBuf,
    real: PathBuf,
    /// The realpath of the skill folder it is or leads to.
    folder: PathBuf,
    backup: PathBuf,
    /// The link's target, as written; `None` for a folder.
    link: Option<PathBuf>,
    /// Its content as [`read_copy`] reads it, or why it cannot be read: a
    /// link that is only registered needs none.
    files: Result<Vec<SnapshotFile>, String>,
    /// The device and inode of the folder it is in.
    dir: (u64, u64),
}

impl Seen {
    /// Whether `self` and `other` are one copy: the same folder, or folders
    /// holding the same files.
    fn same(&self, other: &Seen) -> bool {
        self.folder == other.folder
            || matches!((&self.files, &other.files), (Ok(a), Ok(b)) if a == b)
    }

    /// Whether it holds exactly `files`.
    fn holds(&self, files: &[SnapshotFile]) -> bool {
        self.files.as_deref().is_ok_and(|own| own == files)
    }
}

/// A skill of the canon or a linked folder that has a name.
struct Existing {
    /// Its folder, as the messages show it.
    dir: PathBuf,
    files: Vec<SnapshotFile>,
    linked: bool,
    disabled: bool,
}

/// Everything [`Plan::make`] reads once.
struct Context<'a> {
    paths: &'a Paths,
    repo: &'a Canon,
    manifest: &'a Manifest,
    linked: Linked,
    ownership: Ownership,
    /// What sync distributes now, by name.
    distributed: BTreeMap<String, PathBuf>,
    /// Realpaths of the local folders third-party skills are read from, and
    /// the paths the way to each passes through.
    sources: Vec<(String, PathBuf, Vec<PathBuf>)>,
    /// The canon's realpath.
    canon: PathBuf,
}

impl Plan {
    /// Reads the tool and extra skill directories of the installed tools
    /// and decides what `adopt` does for `request` (module docs). Refuses
    /// (exit 1) a `--from` that names no copy of the skill, a name no
    /// directory holds, and a plan whose moves would leave a tool or extra
    /// skill directory leading nowhere.
    pub fn make(paths: &Paths, repo: &Canon, request: &Request) -> Result<Plan, Failure> {
        let manifest = Manifest::load(repo)?;
        let linked = Linked::read(paths.home(), repo, &manifest);
        let distributed = sync::distributed(paths, repo, &manifest, &linked);
        let canon = repo
            .root()
            .canonicalize()
            .unwrap_or_else(|_| repo.root().to_path_buf());
        let cx = Context {
            paths,
            repo,
            manifest: &manifest,
            ownership: Ownership::new(paths, repo, None),
            distributed,
            sources: local_sources(paths, &manifest),
            linked,
            canon,
        };
        let mut plan = Plan::default();
        let dirs = cx.dirs(&mut plan);
        // A directory left unread may hold a named entry: none is missing then.
        let all_read = plan.left.is_empty();
        let mut found = BTreeSet::new();
        let mut by_name: BTreeMap<String, Vec<Seen>> = BTreeMap::new();
        for dir in &dirs {
            let entries = match sync::read_entries_quietly(&dir.real) {
                Ok(entries) => entries,
                Err(e) => {
                    plan.left(&dir.shown, format!("cannot read it: {e}"));
                    continue;
                }
            };
            for (name, meta) in entries {
                let Some(text) = name.to_str() else {
                    continue;
                };
                if text.starts_with('.') {
                    continue;
                }
                found.insert(text.to_owned());
                if !request.names.is_empty() && !request.names.iter().any(|n| n == text) {
                    continue;
                }
                let named = !request.names.is_empty();
                cx.entry(dir, (&name, &meta, named), &mut plan, &mut by_name);
            }
        }
        for name in request.names.iter().filter(|_| all_read) {
            if !found.contains(name) {
                return Err(Failure::refused(format!(
                    "no tool directory or extra skill directory has an entry `{name}`; nothing was changed"
                )));
            }
        }
        for (name, seen) in by_name {
            cx.name(&name, seen, request, &mut plan)?;
        }
        cx.merge_registrations(&mut plan);
        cx.check_registrations(&mut plan);
        plan.check_groups();
        plan.order(&dirs)?;
        Ok(plan)
    }

    /// Whether the run has nothing to do (it may still leave things).
    pub fn is_empty(&self) -> bool {
        self.copies.is_empty() && self.registrations.is_empty() && self.moves.is_empty()
    }

    fn left(&mut self, path: &Path, why: String) {
        self.left.push(Left {
            path: path.to_owned(),
            why,
        });
    }

    /// Leaves each planned copy whose group folder has the name of a skill
    /// this run registers: each passed its checks against the canon as it
    /// is, but together a group and a skill would share a name.
    fn check_groups(&mut self) {
        let registered: BTreeSet<&str> = self
            .registrations
            .iter()
            .flat_map(|r| r.names.iter().map(String::as_str))
            .collect();
        let clashing: Vec<(String, String)> = self
            .copies
            .iter()
            .filter_map(|copy| {
                let group = copy.skill.strip_prefix("skills/")?.rsplit_once('/')?.0;
                let folder = group.split('/').find(|f| registered.contains(f))?;
                Some((copy.name.clone(), folder.to_owned()))
            })
            .collect();
        for (name, folder) in clashing {
            let at = self
                .copies
                .iter()
                .position(|c| c.name == name)
                .expect("planned");
            let copy = self.copies.remove(at);
            self.moves
                .retain(|m| !matches!(&m.why, Why::Copied(n) if *n == name));
            self.left(
                &copy.from,
                format!(
                    "`{folder}` cannot be a group: this run registers a linked skill of that name; adopt {name} into another group"
                ),
            );
        }
    }

    /// Orders the moves ([`move_order`]) and refuses (exit 1) a plan that
    /// moves an entry a directory it reads resolves through.
    fn order(&mut self, dirs: &[Dir]) -> Result<(), Failure> {
        let order = move_order::order(&self.moves).ok_or_else(|| {
            Failure::operational(
                "cannot find an order to move the entries in: each one left resolves through another; nothing was changed",
            )
        })?;
        let moves = std::mem::take(&mut self.moves);
        self.moves = order.into_iter().map(|i| moves[i].clone()).collect();
        let lines: Vec<String> = dirs
            .iter()
            .filter_map(|dir| {
                let mut hops = on_disk_resolution(&dir.shown);
                hops.push(dir.real.clone());
                let entry = self
                    .moves
                    .iter()
                    .find(|m| hops.iter().any(|hop| hop.starts_with(&m.real)))?;
                Some(format!(
                    "  {}: through {}",
                    dir.shown.display(),
                    entry.path.display()
                ))
            })
            .collect();
        if lines.is_empty() {
            return Ok(());
        }
        Err(Failure::refused(format!(
            "refusing to adopt: these directories lead through an entry adopt would move to the backup, after which they would lead nowhere; replace each with a real folder, nothing was changed:\n{}",
            lines.join("\n")
        )))
    }
}

/// The local folders the canon's third-party skills are read from: each
/// one's realpath and the paths the way to it passes through.
fn local_sources(paths: &Paths, manifest: &Manifest) -> Vec<(String, PathBuf, Vec<PathBuf>)> {
    let mut sources = Vec::new();
    for name in manifest.skills().into_keys() {
        let Some(record) = manifest.source(&name) else {
            continue;
        };
        if !matches!(check_url(&record.url), Ok(UrlKind::Local)) {
            continue;
        }
        let Ok(root) = upstream::local_root(paths, &record.url) else {
            continue;
        };
        let written = upstream::join(&root, &record.path);
        if let Ok(real) = written.canonicalize() {
            sources.push((name, real, move_order::resolution(&written)));
        }
    }
    sources
}

impl Context<'_> {
    /// The tool directories, then the extra skill directories, of the
    /// installed tools, each real directory once (the first tool that reads
    /// it names it). A missing one is passed over; one that cannot be
    /// resolved, or that resolves into the canon or a linked folder, is
    /// left with why: adopt takes nothing from it.
    fn dirs(&self, plan: &mut Plan) -> Vec<Dir> {
        let home = self.paths.home();
        let mut dirs: Vec<Dir> = Vec::new();
        let tools: Vec<&'static AgentTool> = sync::installed_tools(home, self.manifest).collect();
        let all = tools.iter().map(|tool| (*tool, tool.tool_dir(home))).chain(
            tools
                .iter()
                .flat_map(|tool| tool.extra_skill_dirs(home).map(move |dir| (*tool, dir))),
        );
        for (tool, shown) in all {
            match shown.canonicalize() {
                Ok(real) if dirs.iter().any(|d| d.real == real) => {}
                Ok(real) if real.starts_with(&self.canon) => plan.left(
                    &shown,
                    format!(
                        "it resolves into the canon ({}), so adopt takes nothing from it",
                        real.display()
                    ),
                ),
                Ok(real) if let Some(found) = self.linked.reaches_into(&real) => plan.left(
                    &shown,
                    format!(
                        "it resolves into linked folder `{}` ({}), so adopt takes nothing from it",
                        found.id,
                        real.display()
                    ),
                ),
                Ok(real) => dirs.push(Dir { tool, shown, real }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => plan.left(&shown, format!("cannot resolve it: {e}")),
            }
        }
        dirs
    }

    /// Step 1 for the entry `name` (metadata `meta`) of `dir`.
    /// `named` when the user named the entry: then one that is not a skill
    /// folder is left with why, instead of passed over.
    fn entry(
        &self,
        dir: &Dir,
        (name, meta, named): (&OsStr, &std::fs::Metadata, bool),
        plan: &mut Plan,
        by_name: &mut BTreeMap<String, Vec<Seen>>,
    ) {
        let text = name.to_string_lossy().into_owned();
        let (path, real) = (dir.shown.join(name), dir.real.join(name));
        let backup = backup_path(self.paths.home(), dir, name);
        let Some(id) = dir_id(&dir.real) else {
            return;
        };
        let entry = self.ownership.classify(&dir.real, name, meta);
        match entry {
            Entry::ManagedElsewhere if named => plan.left(
                &path,
                "it is managed by another tool; skiman leaves it alone".to_owned(),
            ),
            Entry::Owned(_) | Entry::ManagedElsewhere => {}
            // A cut-short move of an entry the canon or a linked folder now
            // holds (an adopt or import stopped part-way) is finished; any
            // other is left, since its complete copy is in the backup.
            Entry::Moved(copy) if !self.holds(&text) => plan.left(
                &path,
                format!(
                    "{}; then, to adopt the skill, move that copy to {} and run the command again",
                    crate::backup::cut_short(&real, &copy),
                    path.display()
                ),
            ),
            Entry::Moved(_) => {
                if let Some(why) = self.protected(&real, None) {
                    plan.left(&path, why);
                } else {
                    plan.moves.push(Move {
                        resolution: on_disk_resolution(&real),
                        path,
                        real,
                        backup,
                        why: Why::CutShort,
                        was: Was::CutShort,
                        dir: id,
                    });
                }
            }
            Entry::NotASkill if meta.is_symlink() => {
                self.dangling((path, real, backup, id), plan);
            }
            Entry::NotASkill if named => plan.left(
                &path,
                "it is not a skill folder (a folder, or a link to one, holding SKILL.md)"
                    .to_owned(),
            ),
            Entry::NotASkill => {}
            Entry::Foreign => {
                let equivalent = self
                    .distributed
                    .get(&text)
                    .is_some_and(|target| sync::is_equivalent(&real, target));
                if equivalent {
                    return;
                }
                let Ok(folder) = real.canonicalize() else {
                    return;
                };
                if let Some(why) = self.protected(&real, Some(&folder)) {
                    plan.left(&path, why);
                    return;
                }
                if let Err(refusal) = names::check_new_name(&text) {
                    plan.left(&path, rename_by_hand(&refusal, &path));
                    return;
                }
                let files = read_copy(&folder, &text).map_err(|f| f.message);
                let link = meta
                    .is_symlink()
                    .then(|| std::fs::read_link(&real).ok())
                    .flatten();
                by_name.entry(text).or_default().push(Seen {
                    path,
                    real,
                    folder,
                    backup,
                    link,
                    files,
                    dir: id,
                });
            }
        }
    }

    /// Why nothing may be moved out of, or copied through, the entry whose
    /// real path is `real` and which resolves to `folder`: it is or lies in
    /// a registered linked folder (one that breaks a rule too) or leads
    /// into one or into the canon, every entry while a linked folder cannot
    /// be read, or it holds, lies in or is on the way to a third-party
    /// skill's local source. `None` when nothing stops it.
    fn protected(&self, real: &Path, folder: Option<&Path>) -> Option<String> {
        if let Some(found) = self.linked.unreadable() {
            return Some(format!(
                "linked folder `{}` cannot be read now, so skiman cannot tell whether this leads into it; run `skiman sync` to see why",
                found.id
            ));
        }
        if let Some(found) = self.linked.reaches_into(real) {
            return Some(format!(
                "it lies in linked folder `{}`, which skiman never moves anything out of",
                found.id
            ));
        }
        if real.starts_with(&self.canon) {
            return Some(format!(
                "it lies in the canon ({}), which adopt never moves anything out of",
                real.display()
            ));
        }
        if let Some(folder) = folder {
            if let Some(found) = self.linked.reaches_into(folder) {
                let hint = match found.state {
                    State::Read(_) => {
                        "; skiman distributes that folder's skills already, so delete the link once nothing needs it"
                    }
                    _ => "",
                };
                return Some(format!(
                    "it leads into linked folder `{}`, whose content skiman never copies into the canon{hint}",
                    found.id
                ));
            }
            if folder.starts_with(&self.canon) {
                return Some(format!(
                    "it leads into the canon ({}); delete it once nothing needs it",
                    folder.display()
                ));
            }
        }
        let is_folder = std::fs::symlink_metadata(real).is_ok_and(|m| m.is_dir());
        self.sources.iter().find_map(|(name, source, hops)| {
            let reached = source.starts_with(real)
                || hops.iter().any(|hop| hop.starts_with(real))
                || (is_folder && real.starts_with(source));
            reached.then(|| {
                format!(
                    "third-party skill {name} is read from {}, which this holds, lies in or leads through",
                    source.display()
                )
            })
        })
    }

    /// Step 1 for a link that is not a skill folder: dangling when the way
    /// to its target stops at a missing component under HOME; left when it
    /// stops anywhere else, loops or cannot be read; nothing when it leads
    /// to something that is not a skill folder.
    fn dangling(
        &self,
        (path, real, backup, id): (PathBuf, PathBuf, PathBuf, (u64, u64)),
        plan: &mut Plan,
    ) {
        let resolution = resolve(&real);
        let Ok(target) = std::fs::read_link(&real) else {
            return;
        };
        let home = self.paths.home();
        let under_home =
            |p: &Path| p.starts_with(home) || home.canonicalize().is_ok_and(|h| p.starts_with(h));
        match resolution.stop {
            None => {}
            Some(Stop::Missing) if under_home(&resolution.path) => {
                match self.protected(&real, None) {
                    Some(why) => plan.left(&path, why),
                    None => plan.moves.push(Move {
                        resolution: on_disk_resolution(&real),
                        path,
                        real,
                        backup,
                        why: Why::Dangling,
                        was: Was::Link(target),
                        dir: id,
                    }),
                }
            }
            Some(Stop::Missing) => plan.left(
                &path,
                format!(
                    "its target {} is missing, outside your home folder (on a volume that is not mounted?); move it away by hand if it is gone for good",
                    resolution.path.display()
                ),
            ),
            Some(Stop::Loop) => plan.left(&path, "it is a loop of links".to_owned()),
            Some(Stop::Unreadable(e)) => {
                plan.left(&path, format!("the way to its target cannot be read: {e}"))
            }
        }
    }

    /// Whether the canon or a linked folder has a skill `name`.
    fn holds(&self, name: &str) -> bool {
        self.repo.layout().is_ok_and(|l| l.find(name).is_some())
            || self.linked.skill(name).is_some()
    }

    /// The skill `name` of the canon or of a linked folder, read as
    /// [`read_copy`] reads an entry; `Err` with why when it cannot be read.
    fn existing(&self, name: &str) -> Result<Option<Existing>, String> {
        let layout = self.repo.layout().map_err(|f| f.message)?;
        let (dir, linked) = if let Some(placed) = layout.find(name) {
            (self.repo.root().join(placed.path()), false)
        } else if let Some((_, dir)) = self.linked.skill(name) {
            (dir, true)
        } else {
            return Ok(None);
        };
        let files = dir
            .canonicalize()
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))
            .and_then(|real| read_copy(&real, name).map_err(|f| f.message))?;
        let disabled = self
            .manifest
            .skills()
            .get(name)
            .is_some_and(|entry| !entry.enabled);
        Ok(Some(Existing {
            dir,
            files,
            linked,
            disabled,
        }))
    }

    /// Step 2 for the entries `seen` of the name `name`.
    fn name(
        &self,
        name: &str,
        seen: Vec<Seen>,
        request: &Request,
        plan: &mut Plan,
    ) -> Result<(), Failure> {
        let taken = || names::check_not_taken(self.paths, self.repo, name, |_| Ok(false));
        let existing = match self.existing(name) {
            Ok(existing) => existing,
            Err(why) => {
                for s in &seen {
                    let why = match taken() {
                        Err(refusal) => rename_by_hand(&refusal, &s.path),
                        Ok(()) => format!("skill {name} cannot be read: {why}"),
                    };
                    plan.left(&s.path, why);
                }
                return Ok(());
            }
        };
        let picked = match &request.from {
            Some(from) => Some(pick(name, &seen, existing.as_ref(), from, self.paths)?),
            None => None,
        };
        if let Some(existing) = existing {
            self.against_existing(name, seen, &existing, picked, plan);
            return Ok(());
        }
        if let Err(refusal) = taken() {
            for s in &seen {
                plan.left(&s.path, rename_by_hand(&refusal, &s.path));
            }
            return Ok(());
        }
        let (keep, losers): (Vec<Seen>, Vec<Seen>) = match picked {
            Some(Picked::Entry(i)) => {
                let mut seen = seen;
                let keep = seen.remove(i);
                let (same, other) = seen.into_iter().partition(|s| s.same(&keep));
                let mut keep_all: Vec<Seen> = same;
                keep_all.insert(0, keep);
                (keep_all, other)
            }
            Some(Picked::Existing) => {
                unreachable!("pick refuses the canon's folder for a new name")
            }
            None => (seen, Vec::new()),
        };
        // Copies of one folder need no reading; copies of several do.
        let unreadable: Vec<&Seen> = keep.iter().filter(|s| s.files.is_err()).collect();
        if keep.iter().any(|s| s.folder != keep[0].folder) && !unreadable.is_empty() {
            for s in &keep {
                let why = match &s.files {
                    Err(why) => why.clone(),
                    Ok(_) => format!(
                        "another copy of skill {name} cannot be read ({}), so adopt cannot tell whether they differ",
                        unreadable[0].path.display()
                    ),
                };
                plan.left(&s.path, why);
            }
            return Ok(());
        }
        if keep.iter().any(|s| !s.same(&keep[0])) {
            let home = self.paths.home();
            let list: Vec<String> = keep
                .iter()
                .map(|s| root::written_form(home, &s.path))
                .collect();
            for s in &keep {
                plan.left(
                    &s.path,
                    format!(
                        "skill {name} has {} copies that differ ({}); keep one with `skiman adopt {name} --from <path>`",
                        keep.len(),
                        list.join(", ")
                    ),
                );
            }
            return Ok(());
        }
        for loser in losers {
            match &loser.files {
                Err(why) if loser.link.is_none() => plan.left(&loser.path, why.clone()),
                _ => plan
                    .moves
                    .push(moved(loser, Why::NotPicked(name.to_owned()))),
            }
        }
        if !request.copy && self.register(name, &keep, plan) {
            return Ok(());
        }
        if !request.copy
            && let Some(why) = self.upstream(name, &keep)
        {
            for s in &keep {
                plan.left(&s.path, why.clone());
            }
            return Ok(());
        }
        self.copy(name, keep, request.group.as_deref(), plan);
        Ok(())
    }

    /// Step 2 when the canon or a linked folder has the skill `name`.
    fn against_existing(
        &self,
        name: &str,
        seen: Vec<Seen>,
        existing: &Existing,
        picked: Option<Picked>,
        plan: &mut Plan,
    ) {
        let keep_existing = matches!(picked, Some(Picked::Existing));
        for s in seen {
            if let Err(why) = &s.files {
                plan.left(&s.path, why.clone());
            } else if s.holds(&existing.files) {
                let why = Why::Duplicate {
                    name: name.to_owned(),
                    disabled: existing.disabled,
                };
                plan.moves.push(moved(s, why));
            } else if keep_existing {
                plan.moves.push(moved(s, Why::NotPicked(name.to_owned())));
            } else {
                let what = if existing.linked {
                    "the linked skill"
                } else {
                    "the canon's skill"
                };
                plan.left(
                    &s.path,
                    format!(
                        "it differs from {what} {name} ({}); to keep that one and move this to the backup, run `skiman adopt {name} --from {}`; to keep this one, copy what you want into {} first",
                        existing.dir.display(),
                        shell_path(&existing.dir),
                        existing.dir.display()
                    ),
                );
            }
        }
    }

    /// Plans a linked folder for the skill `name` when every link of `keep`
    /// names the same folder kept outside the read directories and the
    /// canon (the first such hop on its way: [`hops`]) and every real
    /// folder of `keep` lies inside the read directories (it then holds
    /// the same, so it moves to the backup). Whether it was planned; when
    /// the links lead elsewhere but disagree, the entries are left.
    fn register(&self, name: &str, keep: &[Seen], plan: &mut Plan) -> bool {
        let links: Vec<&Seen> = keep.iter().filter(|s| s.link.is_some()).collect();
        let elsewhere = |s: &&Seen| self.linked.admits(&s.folder);
        if links.is_empty() || !links.iter().any(elsewhere) {
            return false;
        }
        let chosen: Vec<Option<PathBuf>> = links
            .iter()
            .map(|s| {
                hops(&s.real, &s.folder)
                    .into_iter()
                    .find(|hop| self.linked.admits(hop))
            })
            .collect();
        let first = chosen.first().cloned().flatten();
        let agreed = match &first {
            Some(first) => chosen.iter().all(|c| c.as_ref() == Some(first)),
            None => false,
        };
        let Some(path) = first.filter(|_| agreed) else {
            let named: BTreeSet<String> = chosen
                .iter()
                .flatten()
                .map(|p| p.display().to_string())
                .collect();
            let why = if named.is_empty() {
                format!(
                    "its links lead outside the tool directories, but through no folder skiman could register; adopt it as an own skill with `skiman adopt {name} --copy`"
                )
            } else {
                format!(
                    "its links name different folders ({}); register the one to keep with `skiman linked add <path> --id {name}`, or adopt a copy with `skiman adopt {name} --copy`",
                    named.into_iter().collect::<Vec<_>>().join(", ")
                )
            };
            for s in keep {
                plan.left(&s.path, why.clone());
            }
            return true;
        };
        for s in keep.iter().filter(|s| s.link.is_none()) {
            let why = Why::Duplicate {
                name: name.to_owned(),
                disabled: false,
            };
            plan.moves.push(moved_ref(s, why));
        }
        plan.registrations.push(Registration {
            id: name.to_owned(),
            written: root::written_form(self.paths.home(), &path),
            path,
            names: vec![name.to_owned()],
        });
        true
    }

    /// Why the copy in `keep` is left instead of copied in as an own skill:
    /// it is a git clone with an `origin`, or `npx skills` recorded where it
    /// installed it from. The reason names the commands that track that
    /// upstream, and `--copy`.
    fn upstream(&self, name: &str, keep: &[Seen]) -> Option<String> {
        let copy = format!("or adopt it as an own skill with `skiman adopt {name} --copy`");
        if let Some(record) = npx_record(self.paths.home(), name) {
            let add = record.add_command(name);
            return Some(format!(
                "`npx skills` installed it from {}; to track that upstream with skiman instead, run `{add}`, then `npx skills remove -g {name}` (it removes this copy and its links), then `skiman sync`; {copy}",
                record.describe()
            ));
        }
        keep.iter().find_map(|s| {
            let clone = clone_of(&s.folder)?;
            Some(format!(
                "it is a git clone of {} at {}; to track that upstream, run `{}`, then `skiman adopt {name}` (this clone goes to the backup when it has no changes of its own); {copy}",
                clone.url,
                &clone.commit[..12.min(clone.commit.len())],
                clone.add_command(name)
            ))
        })
    }

    /// Plans the copy of `keep`'s content as the own skill `name` (in
    /// `group`), checked with the everyday rules; every entry goes to the
    /// backup. A copy that breaks a rule is left with why.
    fn copy(&self, name: &str, keep: Vec<Seen>, group: Option<&str>, plan: &mut Plan) {
        let skill = skill_path(group, name);
        let files = match &keep[0].files {
            Ok(files) => files.clone(),
            Err(why) => {
                for s in &keep {
                    plan.left(&s.path, why.clone());
                }
                return;
            }
        };
        if let Some(group) = group
            && let Err(refusal) = names::check_group(self.paths, self.repo, group, name)
        {
            for s in &keep {
                plan.left(&s.path, refusal.message.clone());
            }
            return;
        }
        let change = crate::change::Change {
            pieces: vec![(skill.clone(), crate::change::Want::Folder(files.clone()))],
            command: "adopt",
            save_files: false,
        };
        let tree = WorkingTree::new(self.repo.root());
        let scope = Scope {
            skills: BTreeSet::from([name.to_owned()]),
            consistency: BTreeSet::from([name.to_owned()]),
            ..Scope::default()
        };
        if let Err(refusal) = rules::validate_write(&change.overlay(&tree), &scope) {
            for s in &keep {
                plan.left(&s.path, refusal.message.clone());
            }
            return;
        }
        plan.copies.push(Copy {
            name: name.to_owned(),
            skill,
            from: keep[0].path.clone(),
            files,
        });
        for s in keep {
            plan.moves.push(moved(s, Why::Copied(name.to_owned())));
        }
    }

    /// Registers the parent folder once instead, when two or more planned
    /// registrations name folders in one parent whose skills, as `linked
    /// add` would read it, are exactly theirs, under the id `linked add`
    /// would give it.
    fn merge_registrations(&self, plan: &mut Plan) {
        let mut by_parent: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        for (i, r) in plan.registrations.iter().enumerate() {
            let named_alike = r.path.file_name().is_some_and(|n| *n == *r.id);
            if let (Some(parent), true) = (r.path.parent(), named_alike) {
                by_parent.entry(parent.to_owned()).or_default().push(i);
            }
        }
        let mut merged = Vec::new();
        let mut gone = BTreeSet::new();
        for (parent, members) in by_parent.into_iter().filter(|(_, m)| m.len() > 1) {
            let names: BTreeSet<String> = members
                .iter()
                .map(|&i| plan.registrations[i].id.clone())
                .collect();
            let id = crate::commands::linked::default_id(&parent);
            if linked::invalid_id(&id).is_some()
                || names.contains(&id)
                || !self.linked.admits(&parent)
            {
                continue;
            }
            let Some(text) = self.with_tables(&[(&id, &parent)]) else {
                continue;
            };
            let Ok(candidate) = Manifest::parse(&text) else {
                continue;
            };
            let read = Linked::read(self.paths.home(), self.repo, &candidate);
            let holds = read.folders.iter().any(|f| match &f.state {
                State::Read(contents) => {
                    f.id == id
                        && !contents.single
                        && contents.unprobed.is_empty()
                        && contents.skills.iter().cloned().collect::<BTreeSet<_>>() == names
                }
                _ => false,
            });
            if holds {
                gone.extend(members);
                merged.push(Registration {
                    written: root::written_form(self.paths.home(), &parent),
                    path: parent,
                    names: names.into_iter().collect(),
                    id,
                });
            }
        }
        let mut i = 0;
        plan.registrations.retain(|_| {
            i += 1;
            !gone.contains(&(i - 1))
        });
        plan.registrations.extend(merged);
        plan.registrations.sort_by(|a, b| a.id.cmp(&b.id));
    }

    /// Leaves, with why, each planned registration that `linked add` would
    /// refuse with every planned one added: an id `skiman.toml` already
    /// has, a folder that is not read as wanted, or one that would break a
    /// registration that works now.
    fn check_registrations(&self, plan: &mut Plan) {
        loop {
            let tables: Vec<(&str, &Path)> = plan
                .registrations
                .iter()
                .map(|r| (r.id.as_str(), r.path.as_path()))
                .collect();
            let taken = plan.registrations.iter().find_map(|r| {
                let entry = self.manifest.linked().into_iter().find(|e| e.id == r.id)?;
                let at = entry.path.unwrap_or_else(|m| m.path.unwrap_or_default());
                Some((
                    r.id.clone(),
                    format!(
                        "skiman.toml already has [linked.{}] for {at}; if that folder is gone for good, run `skiman linked remove {}`, then `skiman adopt {}` again",
                        r.id,
                        r.id,
                        r.names.join(" ")
                    ),
                ))
            });
            let refused = match (taken, self.with_tables(&tables)) {
                (Some(taken), _) => Some(taken),
                (None, None) => plan.registrations.first().map(|r| {
                    (
                        r.id.clone(),
                        "skiman.toml cannot take the new table".to_owned(),
                    )
                }),
                (None, Some(text)) => self.refused_registration(&text, &plan.registrations),
            };
            let Some((id, why)) = refused else {
                return;
            };
            let at = plan.registrations.iter().position(|r| r.id == id).unwrap();
            let gone = plan.registrations.remove(at);
            // Its real folders were planned as its duplicates; they stay too.
            plan.moves.retain(
                |m| !matches!(&m.why, Why::Duplicate { name, .. } if gone.names.contains(name)),
            );
            for name in &gone.names {
                plan.left(
                    &gone.path,
                    format!("skill {name} is not registered from here: {why}"),
                );
            }
        }
    }

    /// The first planned registration in `registrations` that the canon's
    /// `skiman.toml` as `text` makes fail, and why.
    fn refused_registration(
        &self,
        text: &str,
        registrations: &[Registration],
    ) -> Option<(String, String)> {
        let candidate = match Manifest::parse(text) {
            Ok(candidate) => candidate,
            Err(e) => return registrations.first().map(|r| (r.id.clone(), e.to_string())),
        };
        let home = self.paths.home();
        let read = Linked::read(home, self.repo, &candidate);
        for r in registrations {
            let folder = read.folders.iter().find(|f| f.id == r.id)?;
            let why = match &folder.state {
                State::Read(_) => {
                    let names: BTreeSet<String> = Linked::skill_names(folder).into_iter().collect();
                    let wanted: BTreeSet<String> = r.names.iter().cloned().collect();
                    (names != wanted).then(|| {
                        format!(
                            "{} holds the skills {} there, not {}",
                            r.path.display(),
                            names.into_iter().collect::<Vec<_>>().join(", "),
                            r.names.join(", ")
                        )
                    })
                }
                State::Missing => Some(format!("{} is not an existing folder", r.path.display())),
                State::Broken(why) | State::Unreadable(why) => Some(why.clone()),
            };
            if let Some(why) = why {
                return Some((r.id.clone(), why));
            }
        }
        // Nor may a registration that works now break.
        for was in self
            .linked
            .folders
            .iter()
            .filter(|f| !matches!(f.state, State::Broken(_)))
        {
            if let Some(now) = read.folders.iter().find(|f| f.id == was.id)
                && let State::Broken(why) = &now.state
            {
                let r = registrations.first()?;
                return Some((
                    r.id.clone(),
                    format!("it would break linked folder `{}` ({why})", was.id),
                ));
            }
        }
        None
    }

    /// The canon's `skiman.toml` with a `[linked.<id>]` table for each of
    /// `tables`; `None` when an id is taken or the file cannot take one.
    fn with_tables(&self, tables: &[(&str, &Path)]) -> Option<String> {
        let file = self.repo.manifest_file();
        let mut text = crate::fsutil::read_text(&file).ok()?.unwrap_or_default();
        for (id, path) in tables {
            if self.manifest.linked().iter().any(|e| e.id == *id) {
                return None;
            }
            let written = root::written_form(self.paths.home(), path);
            text = manifest::with_linked(&text, id, &written).ok()?;
        }
        Some(text)
    }
}

/// The copy `--from` picked of a skill.
enum Picked {
    /// The skill the canon or a linked folder has.
    Existing,
    /// This entry of the name.
    Entry(usize),
}

/// What `from` picks among the entries `seen` of the skill `name` and the
/// skill the canon or a linked folder has. Refuses (exit 1) what picks no
/// copy, a tool whose directories hold copies that differ, and an entry
/// picked over an existing skill (copy what you want into it by hand).
fn pick(
    name: &str,
    seen: &[Seen],
    existing: Option<&Existing>,
    from: &From,
    paths: &Paths,
) -> Result<Picked, Failure> {
    let refused = |why: String| Failure::refused(format!("{why}; nothing was changed"));
    let entry = match from {
        From::Tool(id) => {
            let tool = crate::tools::TOOLS
                .iter()
                .find(|t| t.id == *id)
                .expect("clap accepts only known tool ids");
            let home = paths.home();
            let mut dirs: Vec<PathBuf> = std::iter::once(tool.tool_dir(home))
                .chain(tool.extra_skill_dirs(home))
                .filter_map(|d| d.canonicalize().ok())
                .collect();
            dirs.dedup();
            let held: Vec<usize> = (0..seen.len())
                .filter(|&i| {
                    seen[i]
                        .real
                        .parent()
                        .is_some_and(|p| dirs.iter().any(|d| d == p))
                })
                .collect();
            let Some(&first) = held.first() else {
                return Err(refused(format!(
                    "the directories of `{id}` hold no foreign copy of skill {name}"
                )));
            };
            if held.iter().any(|&i| !seen[i].same(&seen[first])) {
                return Err(refused(format!(
                    "the copies of skill {name} in the directories of `{id}` differ; give the path of the one to keep"
                )));
            }
            first
        }
        From::Path(given) => {
            let real = given.canonicalize().ok();
            if let Some(existing) = existing
                && existing.dir.canonicalize().ok() == real
                && real.is_some()
            {
                return Ok(Picked::Existing);
            }
            let found = seen.iter().position(|s| {
                s.path == *given
                    || s.real == *given
                    || given
                        .parent()
                        .and_then(|p| p.canonicalize().ok())
                        .is_some_and(|p| {
                            Some(p.join(given.file_name().unwrap_or_default()))
                                == Some(s.real.clone())
                        })
            });
            let Some(found) = found else {
                let mut copies: Vec<String> =
                    seen.iter().map(|s| s.path.display().to_string()).collect();
                if let Some(existing) = existing {
                    copies.push(existing.dir.display().to_string());
                }
                return Err(refused(format!(
                    "{} is no copy of skill {name}; its copies are: {}",
                    given.display(),
                    copies.join(", ")
                )));
            };
            found
        }
    };
    if let Some(existing) = existing {
        if seen[entry].holds(&existing.files) {
            return Ok(Picked::Existing);
        }
        return Err(refused(format!(
            "skill {name} is in {} already, and adopt never writes over it; copy what you want from {} into it by hand, then run `skiman adopt {name} --from {}`",
            existing.dir.display(),
            seen[entry].path.display(),
            shell_path(&existing.dir)
        )));
    }
    Ok(Picked::Entry(entry))
}

fn moved(s: Seen, why: Why) -> Move {
    moved_ref(&s, why)
}

/// The move of `s`, a link or a folder whose content was read.
fn moved_ref(s: &Seen, why: Why) -> Move {
    Move {
        resolution: on_disk_resolution(&s.real),
        path: s.path.clone(),
        real: s.real.clone(),
        backup: s.backup.clone(),
        why,
        was: match (&s.link, &s.files) {
            (Some(target), _) => Was::Link(target.clone()),
            (None, Ok(files)) => Was::Folder(files.clone()),
            (None, Err(_)) => unreachable!("a folder moves only once its content was read"),
        },
        dir: s.dir,
    }
}

/// The device and inode of the folder `dir`, a realpath.
pub fn dir_id(dir: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(dir).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

/// [`move_order::resolution`] of `path`, with each path on the way also
/// spelled as it is on disk, so that a link typed in another letter case
/// than the folder it passes through still counts as passing through it.
fn on_disk_resolution(path: &Path) -> Vec<PathBuf> {
    let mut hops = move_order::resolution(path);
    let spelled: Vec<PathBuf> = hops
        .iter()
        .map(|hop| crate::fsutil::realpath_as_far_as_exists(hop))
        .collect();
    for hop in spelled {
        if !hops.contains(&hop) {
            hops.push(hop);
        }
    }
    hops
}

/// Where the entry `name` of `dir` goes in the backup: `<tool id>/<name>`
/// for a tool directory, `<tool id>/<directory under HOME>/<name>` for an
/// extra skill directory.
fn backup_path(home: &Path, dir: &Dir, name: &OsStr) -> PathBuf {
    let tool_dir = dir.tool.tool_dir(home);
    let is_tool_dir = tool_dir.canonicalize().is_ok_and(|real| real == dir.real);
    let base = PathBuf::from(dir.tool.id);
    if is_tool_dir {
        return base.join(name);
    }
    let under = dir.shown.strip_prefix(home).unwrap_or(&dir.shown);
    base.join(under).join(name)
}

/// The paths a link at `at` names on its way to the skill folder `folder`
/// (a realpath): each link's target as written, made absolute against the
/// realpath of the folder the link is in, while it resolves to `folder`;
/// then `folder` itself. A hop that is a link leads to the next.
pub fn hops(at: &Path, folder: &Path) -> Vec<PathBuf> {
    let mut hops = Vec::new();
    let mut link = at.to_path_buf();
    for _ in 0..40 {
        let (Ok(target), Some(parent)) = (std::fs::read_link(&link), link.parent()) else {
            break;
        };
        let Ok(parent) = parent.canonicalize() else {
            break;
        };
        let hop = absolute_lexical(&parent, &target);
        if hop.canonicalize().ok().as_deref() != Some(folder) {
            break;
        }
        hops.push(hop.clone());
        if !std::fs::symlink_metadata(&hop).is_ok_and(|m| m.is_symlink()) {
            break;
        }
        link = hop;
    }
    if hops.last().map(PathBuf::as_path) != Some(folder) {
        hops.push(folder.to_path_buf());
    }
    hops
}

/// The files of a copy of the skill folder `folder` (a realpath) as
/// `adopt` writes it: its content as a local folder (path safety applies;
/// `.git/` and the ignored names are left out), with the `name` line of
/// `SKILL.md` set to `name`.
pub fn read_copy(folder: &Path, name: &str) -> Result<Vec<SnapshotFile>, Failure> {
    let mut snapshot = Snapshot::read_local(folder)?;
    let label = format!("{}/SKILL.md", folder.display());
    let Some(file) = snapshot.files.iter_mut().find(|f| f.path == "SKILL.md") else {
        return Err(Failure::refused(format!("{label} is not a regular file")));
    };
    let skill_md = SkillMd::parse(&label, &file.content)?;
    if skill_md.name() != Some(name) {
        file.content = skill_md.with_name(name)?.into_bytes();
    }
    Ok(snapshot.files)
}

/// Why an entry whose name skiman refuses (`refusal`) stays at `path`.
fn rename_by_hand(refusal: &Failure, path: &Path) -> String {
    format!(
        "{}; rename or move the foreign entry {} by hand (to adopt it, give it a valid, free name and adopt that name)",
        refusal.message,
        path.display()
    )
}

/// `path` quoted for a shell when it needs to be.
fn shell_path(path: &Path) -> String {
    crate::project::shell_quote(&path.display().to_string())
}

/// What `npx skills` recorded about a skill it installed globally.
struct NpxRecord {
    source: String,
    url: Option<String>,
    /// The folder of the skill in the source, without `SKILL.md`.
    path: Option<String>,
    commit: Option<String>,
}

impl NpxRecord {
    fn describe(&self) -> String {
        let mut text = self.url.clone().unwrap_or_else(|| self.source.clone());
        if let Some(path) = &self.path {
            text.push_str(&format!(" ({path})"));
        }
        text
    }

    /// The `skiman add` command that installs the same skill: a GitHub tree
    /// URL at the recorded commit when both are known, else the source.
    fn add_command(&self, name: &str) -> String {
        let github = self
            .url
            .as_deref()
            .and_then(|u| u.strip_prefix("https://github.com/"))
            .map(|rest| rest.trim_end_matches('/').trim_end_matches(".git"));
        match (github, &self.commit, &self.path) {
            (Some(repo), Some(commit), Some(path)) if !path.is_empty() => {
                format!("skiman add https://github.com/{repo}/tree/{commit}/{path} --name {name}")
            }
            _ => format!(
                "skiman add {} --name {name}",
                self.url.as_deref().unwrap_or(&self.source)
            ),
        }
    }
}

/// The record `npx skills` keeps for the global skill `name`: in
/// `$XDG_STATE_HOME/skills/.skill-lock.json` when that variable is set,
/// else `~/.agents/.skill-lock.json` (where vercel-labs/skills 1.9.1 keeps
/// it). `None` when there is none or it cannot be read.
fn npx_record(home: &Path, name: &str) -> Option<NpxRecord> {
    let file = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(state) => PathBuf::from(state).join("skills/.skill-lock.json"),
        None => home.join(".agents/.skill-lock.json"),
    };
    let lock: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    let entry = lock.get("skills")?.get(name)?;
    let text = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
    let path = text("skillPath").map(|p| {
        p.trim_end_matches("SKILL.md")
            .trim_end_matches('/')
            .to_owned()
    });
    Some(NpxRecord {
        source: text("source")?,
        url: text("sourceUrl"),
        path,
        commit: text("commit"),
    })
}

/// A git clone at the top of a skill folder.
struct Clone {
    url: String,
    commit: String,
}

impl Clone {
    /// `skiman add <url> --ref <commit> --name <name>`: the clone's commit,
    /// installed under the entry's name, whatever its `SKILL.md` says.
    fn add_command(&self, name: &str) -> String {
        format!(
            "skiman add {} --ref {} --name {name}",
            self.url, self.commit
        )
    }
}

/// The `origin` and `HEAD` of the git clone whose top is `folder`; `None`
/// when `folder` holds no `.git`, has no `origin`, or git cannot tell.
fn clone_of(folder: &Path) -> Option<Clone> {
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
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn the_hops_of_an_apps_link_start_with_its_stable_link_and_end_at_the_folder() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let skill = root.join("app/1.2/skills/ego");
        std::fs::create_dir_all(&skill).unwrap();
        symlink(root.join("app/1.2"), root.join("app/current")).unwrap();
        std::fs::create_dir_all(root.join("share")).unwrap();
        symlink(root.join("app/current/skills/ego"), root.join("share/ego")).unwrap();
        std::fs::create_dir_all(root.join("tools")).unwrap();
        symlink("../share/ego", root.join("tools/ego")).unwrap();
        assert_eq!(
            hops(&root.join("tools/ego"), &skill),
            vec![
                root.join("share/ego"),
                root.join("app/current/skills/ego"),
                skill.clone()
            ]
        );
    }

    #[test]
    fn a_hop_that_leads_elsewhere_once_spelled_lexically_ends_the_hops() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let skill = root.join("real/skill");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        // `via/..` is `a/b/..` on disk, `.` lexically.
        symlink(root.join("a/b"), root.join("via")).unwrap();
        std::fs::create_dir_all(root.join("a/real")).unwrap();
        symlink(&skill, root.join("a/real/skill")).unwrap();
        std::fs::create_dir_all(root.join("tools")).unwrap();
        symlink(root.join("via/../real/skill"), root.join("tools/skill")).unwrap();
        assert_eq!(hops(&root.join("tools/skill"), &skill), vec![skill.clone()]);
    }
}
