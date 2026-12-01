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

use crate::canon::Canon;
use crate::failure::Failure;
use crate::fsutil::absolute_lexical;
use crate::layout::skill_path;
use crate::linked::path::{Stop, overlap, resolve, spelled};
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

mod installed;
use installed::{clone_of, npx_record};

/// What the user asked `adopt` for.
#[derive(Debug, Clone, Default)]
pub struct Request {
    /// The names to adopt; empty for every foreign skill and dangling link.
    pub names: Vec<String>,
    /// The copy to keep of the one name given.
    pub from: Option<Keep>,
    /// Where own skills go: `skills/<group>/<name>`.
    pub group: Option<String>,
    /// Copy every named skill in as an own skill, even one kept elsewhere
    /// or one whose upstream is known.
    pub copy: bool,
}

/// The copy `--from` picks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keep {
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
    /// It replaces the own skill's folder, picked with `--from`; the old
    /// content goes to the backup.
    pub replaces: bool,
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
    /// The links that lead to it, as shown: they stay, and are named when
    /// the registration is left.
    pub entries: Vec<PathBuf>,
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
    /// It is the entry `--from` named.
    pub picked: bool,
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
    /// A link whose target is missing: the way to it stops at this path.
    Dangling { missing: PathBuf },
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

/// What step 1 gathers for step 2, by name.
#[derive(Default)]
struct Gathered {
    /// The entries that go on to their name.
    seen: BTreeMap<String, Vec<Seen>>,
    /// The real paths of the equivalent links: what `--from` named before
    /// an adopt stopped after registering their folder.
    equivalent: BTreeMap<String, Vec<PathBuf>>,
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
}

/// A skill of the canon or a linked folder that has a name.
struct Existing {
    /// Its folder, as the messages show it.
    dir: PathBuf,
    /// Its content as [`read_copy`] reads it; for a linked skill, why it
    /// cannot be read so (a link inside, say), since `--from` can name it
    /// without its content.
    files: Result<Vec<SnapshotFile>, String>,
    /// What it is.
    kind: Kind,
    disabled: bool,
}

/// Why a named entry that is no skill folder is left.
const NOT_A_SKILL: &str = "it is not a skill folder (a folder, or a link to one, holding SKILL.md)";

/// What kind of skill an [`Existing`] one is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// An own skill at this canon path (`skills/[<group>/]<name>`).
    Own(String),
    ThirdParty,
    Linked,
}

impl Existing {
    /// Whether the entry `s` holds what this skill holds. A third-party
    /// skill's folder lacks the upstream's `.gitignore`, `.gitattributes`
    /// and `.gitmodules`, so a clone of its upstream is compared without them.
    fn held_by(&self, s: &Seen) -> bool {
        let (Ok(files), Ok(own)) = (&s.files, &self.files) else {
            return false;
        };
        match self.kind {
            Kind::ThirdParty => {
                let kept: Vec<&SnapshotFile> = files
                    .iter()
                    .filter(|f| !crate::snapshot::is_git_file(&f.path))
                    .collect();
                kept.len() == own.len() && kept.iter().zip(own).all(|(a, b)| *a == b)
            }
            _ => files == own,
        }
    }
}

/// What became of the copy `adopt` keeps of a name.
enum Outcome {
    /// Planned: copied, registered or replacing.
    Planned,
    /// Left, with why.
    Left,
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
    /// The realpaths of the directories adopt reads: a folder in one is
    /// no folder kept elsewhere, whatever links lead there.
    read: Vec<PathBuf>,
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
        let mut cx = Context {
            paths,
            repo,
            manifest: &manifest,
            ownership: Ownership::new(paths, repo, None),
            distributed,
            sources: local_sources(paths, &manifest),
            linked,
            canon,
            read: Vec::new(),
        };
        let mut plan = Plan::default();
        let dirs = cx.dirs(&mut plan);
        cx.read = dirs.iter().map(|d| d.real.clone()).collect();
        // A directory left unread may hold a named entry: none is missing then.
        let mut all_read = plan.left.is_empty();
        let mut found = BTreeSet::new();
        let mut gathered = Gathered::default();
        for dir in &dirs {
            let entries = match sync::read_entries_quietly(&dir.real) {
                Ok(entries) => entries,
                Err(e) => {
                    plan.left(&dir.shown, format!("cannot read it: {e}"));
                    all_read = false;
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
                cx.entry(dir, (&name, &meta, named), &mut plan, &mut gathered);
            }
        }
        // A named skill the canon or a linked folder has, with no entry left
        // (an adopt stopped after its last move), has nothing more to do.
        for name in request.names.iter().filter(|_| all_read) {
            if !found.contains(name) && !cx.holds(name) {
                return Err(Failure::refused(format!(
                    "no tool directory or extra skill directory has an entry `{name}`; nothing was changed"
                )));
            }
        }
        // A `--from` path that is there but names no copy is refused even
        // when no foreign copy is left; `pick` alone decides what it may
        // name. An entry step 1 left keeps its own reason.
        if let (Some(from @ Keep::Path(given)), [name]) = (&request.from, request.names.as_slice())
            && !gathered.seen.contains_key(name)
            && std::fs::symlink_metadata(given).is_ok()
            && !plan.left.iter().any(|left| same_entry(&left.path, given))
        {
            let existing = cx.existing(name).ok().flatten();
            let settled = gathered.equivalent.get(name).cloned().unwrap_or_default();
            pick(name, (&[], &settled), existing.as_ref(), from, paths)?;
        }
        for (name, seen) in gathered.seen {
            let settled = gathered.equivalent.remove(&name).unwrap_or_default();
            cx.name(&name, (seen, &settled), request, &mut plan)?;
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
            self.copies.retain(|c| c.name != name);
            let why = format!(
                "`{folder}` cannot be a group: this run registers a linked skill of that name; adopt {name} into another group"
            );
            self.withdraw(&name, &why);
        }
    }

    /// Leaves each skill whose kept copy has to move before a copy `--from`
    /// did not pick (the kept one lies in, or leads into, that copy): a run
    /// stopped between the two could not tell which copy was picked, so
    /// the same command could not finish it. Nothing of it is written.
    fn keep_picks_last(&mut self) {
        let mut early = BTreeSet::new();
        for (i, m) in self.moves.iter().enumerate() {
            let kept = match &m.why {
                Why::Copied(name) | Why::Duplicate { name, .. } if m.picked => name,
                _ => continue,
            };
            let later = self.moves[i + 1..]
                .iter()
                .any(|l| matches!(&l.why, Why::NotPicked(n) if n == kept));
            if later {
                early.insert(kept.clone());
            }
        }
        for name in early {
            self.copies.retain(|c| c.name != name);
            let why = format!(
                "the copy of {name} picked with --from lies in, or leads into, another copy of it that adopt would move after it; move one of the two by hand, or pick the other"
            );
            self.withdraw(&name, &why);
        }
    }

    /// Marks the move of the entry at `path`, the one `--from` named.
    fn mark_picked(&mut self, path: &Path) {
        for m in self.moves.iter_mut().filter(|m| m.path == path) {
            m.picked = true;
        }
    }

    /// Takes back every move this plan made for the skill `name` (its
    /// duplicates, its copied originals, the copies `--from` did not pick)
    /// and leaves each of those entries with `why`.
    fn withdraw(&mut self, name: &str, why: &str) {
        let (gone, kept): (Vec<Move>, Vec<Move>) =
            std::mem::take(&mut self.moves).into_iter().partition(|m| {
                matches!(&m.why, Why::Duplicate { name: n, .. } | Why::Copied(n) | Why::NotPicked(n) if n == name)
            });
        self.moves = kept;
        for m in gone {
            self.left(&m.path, why.to_owned());
        }
    }

    /// Orders the moves ([`move_order`]), leaves each skill whose picked
    /// copy would then move too early ([`Plan::keep_picks_last`]), and
    /// refuses (exit 1) a plan that moves an entry a directory it reads, or
    /// a folder it registers, resolves through.
    fn order(&mut self, dirs: &[Dir]) -> Result<(), Failure> {
        let order = move_order::order(&self.moves).ok_or_else(|| {
            Failure::operational(
                "cannot find an order to move the entries in: each one left resolves through another; nothing was changed",
            )
        })?;
        let moves = std::mem::take(&mut self.moves);
        self.moves = order.into_iter().map(|i| moves[i].clone()).collect();
        self.keep_picks_last();
        // A read directory, or a folder this run registers, that leads
        // through a moving entry would lead nowhere once it moved.
        let through = |path: &Path, real: Option<&Path>| {
            let mut hops = on_disk_resolution(path);
            hops.extend(real.map(Path::to_path_buf));
            let entry = self
                .moves
                .iter()
                .find(|m| hops.iter().any(|hop| hop.starts_with(&m.real)))?;
            Some(format!(
                "  {}: through {}",
                path.display(),
                entry.path.display()
            ))
        };
        let lines: Vec<String> = dirs
            .iter()
            .filter_map(|dir| through(&dir.shown, Some(&dir.real)))
            .chain(
                self.registrations
                    .iter()
                    .filter_map(|r| through(&r.path, None)),
            )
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
        // Kept while the folder is missing too (an unmounted drive): the
        // link to it is still its source.
        let written = upstream::join(&root, &record.path);
        let real = written.canonicalize().unwrap_or_else(|_| spelled(&written));
        sources.push((name, real, on_disk_resolution(&written)));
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
                        "it resolves into the canon ({}), so adopt takes nothing from it; skiman links the canon's skills into the tool directories already, so remove this link",
                        real.display()
                    ),
                ),
                Ok(real) if let Some(found) = self.linked.reaches_into(&real) => {
                    // Only a directory that is the linked folder itself, a
                    // folder of skills that was read, has all of them
                    // distributed already.
                    let is_it = found
                        .path
                        .as_ref()
                        .and_then(|p| p.canonicalize().ok())
                        .is_some_and(|p| p == real);
                    let way = match &found.state {
                        State::Read(contents) if is_it && !contents.single => {
                            "; skiman distributes that folder's skills already, so remove this link"
                        }
                        _ => "; point this directory elsewhere, or move the linked folder",
                    };
                    plan.left(
                        &shown,
                        format!(
                            "it resolves into linked folder `{}` ({}), so adopt takes nothing from it{way}",
                            found.id,
                            real.display()
                        ),
                    )
                }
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
        gathered: &mut Gathered,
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
                        picked: false,
                    });
                }
            }
            Entry::NotASkill if meta.is_symlink() => {
                self.dangling((path, real, backup, id), named, plan);
            }
            Entry::NotASkill if named => plan.left(&path, NOT_A_SKILL.to_owned()),
            Entry::NotASkill => {}
            Entry::Foreign => {
                let is_equivalent = self
                    .distributed
                    .get(&text)
                    .is_some_and(|target| sync::is_equivalent(&real, target));
                if is_equivalent {
                    gathered.equivalent.entry(text).or_default().push(real);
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
                gathered.seen.entry(text).or_default().push(Seen {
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
        named: bool,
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
            None if named => plan.left(&path, NOT_A_SKILL.to_owned()),
            None => {}
            Some(Stop::Missing) if under_home(&resolution.path) => {
                match self.protected(&real, None) {
                    Some(why) => plan.left(&path, why),
                    None => plan.moves.push(Move {
                        resolution: on_disk_resolution(&real),
                        path,
                        real,
                        backup,
                        why: Why::Dangling {
                            missing: resolution.path.clone(),
                        },
                        was: Was::Link(target),
                        dir: id,
                        picked: false,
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
    /// [`read_copy`] reads an entry; `Err` with why when a canon skill
    /// cannot be read so (a linked one keeps its folder and kind, its
    /// content an `Err`).
    fn existing(&self, name: &str) -> Result<Option<Existing>, String> {
        let layout = self.repo.layout().map_err(|f| f.message)?;
        let (dir, kind) = if let Some(placed) = layout.find(name) {
            let kind = match self.manifest.source(name) {
                Some(_) => Kind::ThirdParty,
                None => Kind::Own(placed.path()),
            };
            (self.repo.root().join(placed.path()), kind)
        } else if let Some((_, dir)) = self.linked.skill(name) {
            (dir, Kind::Linked)
        } else {
            return Ok(None);
        };
        let files = dir
            .canonicalize()
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))
            .and_then(|real| read_copy(&real, name).map_err(|f| f.message));
        // A canon skill adopt cannot read takes the name; a linked one is
        // still the skill `--from` may keep.
        let files = match (files, &kind) {
            (Err(why), Kind::Own(_) | Kind::ThirdParty) => return Err(why),
            (files, _) => files,
        };
        let disabled = self
            .manifest
            .skills()
            .get(name)
            .is_some_and(|entry| !entry.enabled);
        Ok(Some(Existing {
            dir,
            files,
            kind,
            disabled,
        }))
    }

    /// Step 2 for the entries `seen` of the name `name`.
    /// `settled` holds the real paths of the name's equivalent links.
    fn name(
        &self,
        name: &str,
        (seen, settled): (Vec<Seen>, &[PathBuf]),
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
            Some(from) => Some(pick(
                name,
                (&seen, settled),
                existing.as_ref(),
                from,
                self.paths,
            )?),
            None => None,
        };
        if let Some(existing) = existing {
            self.against_existing(name, (seen, &existing), (picked, request.copy), plan);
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
            Some(Picked::Existing(_)) => {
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
        // The other copies move before the kept one's own entries: a run
        // stopped between them finds the kept entry where `--from` names it.
        let mark = plan.moves.len();
        // `--from` put the picked copy first.
        let picked = request.from.as_ref().map(|_| keep[0].path.clone());
        let outcome = if request.copy {
            self.copy(name, keep, request.group.as_deref(), plan)
        } else if let Some(outcome) = self.register(name, &keep, plan) {
            outcome
        } else if let Some(why) = self.upstream(name, &keep, (picked.as_deref(), false)) {
            for s in &keep {
                plan.left(&s.path, why.clone());
            }
            Outcome::Left
        } else {
            self.copy(name, keep, request.group.as_deref(), plan)
        };
        // The other copies go only once the one kept is in.
        let mut first = Vec::new();
        for loser in losers {
            match (&outcome, &loser.files) {
                (Outcome::Planned, Err(why)) if loser.link.is_none() => {
                    plan.left(&loser.path, why.clone())
                }
                (Outcome::Planned, _) => first.push(moved(&loser, Why::NotPicked(name.to_owned()))),
                (Outcome::Left, _) => plan.left(
                    &loser.path,
                    format!("it stays while the copy of {name} picked with --from is left"),
                ),
            }
        }
        plan.moves.splice(mark..mark, first);
        if let Some(path) = &picked {
            plan.mark_picked(path);
        }
        Ok(())
    }

    /// Step 2 when the canon or a linked folder has the skill `name`: an
    /// entry holding the same goes to the backup, one holding other content
    /// is left; `--from` keeps the existing skill, or picks an entry whose
    /// content replaces an own skill's folder.
    /// A picked entry whose upstream is known is left as on a new name,
    /// unless `copy` says to adopt it as an own skill anyway.
    fn against_existing(
        &self,
        name: &str,
        (seen, existing): (Vec<Seen>, &Existing),
        (picked, copy): (Option<Picked>, bool),
        plan: &mut Plan,
    ) {
        if let Some(Picked::Entry(i)) = picked {
            // When the picked copy is left, so is every other copy: with the
            // picked copy's reason where it holds the same, else with why.
            let leave = |plan: &mut Plan, why: &str| {
                for s in &seen {
                    let why = if s.same(&seen[i]) {
                        why.to_owned()
                    } else {
                        format!("it stays while the copy of {name} picked with --from is left")
                    };
                    plan.left(&s.path, why);
                }
            };
            let picked = std::slice::from_ref(&seen[i]);
            if !copy && let Some(why) = self.upstream(name, picked, (Some(&seen[i].path), true)) {
                leave(plan, &why);
                return;
            }
            let Kind::Own(skill) = &existing.kind else {
                unreachable!("pick refuses an entry over a third-party or linked skill")
            };
            let Ok(files) = seen[i].files.clone() else {
                unreachable!("pick refuses a copy it cannot read")
            };
            if let Err(why) = self.check_copy(name, skill, &files) {
                leave(plan, &why);
                return;
            }
            plan.copies.push(Copy {
                name: name.to_owned(),
                skill: skill.clone(),
                from: seen[i].path.clone(),
                files,
                replaces: true,
            });
            // The other copies first, as in [`Context::name`].
            let kept = &seen[i];
            for s in seen.iter().filter(|s| !s.same(kept)) {
                match &s.files {
                    Err(why) if s.link.is_none() => plan.left(&s.path, why.clone()),
                    _ => plan.moves.push(moved(s, Why::NotPicked(name.to_owned()))),
                }
            }
            // The picked entry itself last, for the same reason.
            for s in seen.iter().filter(|s| s.same(kept) && s.real != kept.real) {
                plan.moves.push(moved(s, Why::Copied(name.to_owned())));
            }
            plan.moves.push(moved(kept, Why::Copied(name.to_owned())));
            plan.mark_picked(&kept.path);
            return;
        }
        let named = match &picked {
            Some(Picked::Existing(named)) => Some(named.clone()),
            _ => None,
        };
        let keep_existing = named.is_some();
        // Duplicates move after the copies `--from` did not pick: a run
        // stopped between them still finds the picked copy, and one stopped
        // later finds only duplicates ([`settled_by`]).
        let mut duplicates = Vec::new();
        for s in seen {
            if existing.held_by(&s) {
                let why = Why::Duplicate {
                    name: name.to_owned(),
                    disabled: existing.disabled,
                };
                duplicates.push(moved(&s, why));
            } else if let Err(why) = &s.files {
                // A link moves without its content, as in the other loops.
                match keep_existing && s.link.is_some() {
                    true => plan.moves.push(moved(&s, Why::NotPicked(name.to_owned()))),
                    false => plan.left(&s.path, why.clone()),
                }
            } else if keep_existing {
                plan.moves.push(moved(&s, Why::NotPicked(name.to_owned())));
            } else {
                let home = self.paths.home();
                let dir = root::written_form(home, &existing.dir);
                let upstream = self.upstream(name, std::slice::from_ref(&s), (Some(&s.path), true));
                let keep_this = match (&existing.kind, upstream) {
                    // A clone picked over an own skill would lose its upstream.
                    (Kind::Own(_), Some(upstream)) => format!("as for this one, {upstream}"),
                    (Kind::Own(_), None) => format!(
                        "to make this one the skill, run `skiman adopt {name} --from {}`",
                        shell_path(&s.path)
                    ),
                    (Kind::ThirdParty, _) => format!(
                        "to keep this one's changes, copy them into {dir} (they become local modifications)"
                    ),
                    (Kind::Linked, _) => format!(
                        "to keep this one's changes, copy them into {dir}, where the skill is edited"
                    ),
                };
                let differs = match (&existing.kind, &existing.files) {
                    (Kind::Linked, Ok(_)) => {
                        format!("it differs from the linked skill {name} ({dir})")
                    }
                    (Kind::Linked, Err(why)) => format!(
                        "adopt cannot tell whether it differs from the linked skill {name} ({dir}), which it cannot read as a copy ({why})"
                    ),
                    _ => format!("it differs from the canon's skill {name} ({dir})"),
                };
                plan.left(
                    &s.path,
                    format!(
                        "{differs}; to keep that one and move this to the backup, run `skiman adopt {name} --from {}`; {keep_this}",
                        shell_path(&existing.dir),
                    ),
                );
            }
        }
        plan.moves.extend(duplicates);
        if let Some(Some(path)) = named {
            plan.mark_picked(&path);
        }
    }

    /// Whether `path` could be registered as a linked folder and neither
    /// lies in nor holds a directory adopt reads (as spelled and resolved):
    /// adopt moves entries out of those, and nothing is moved out of a
    /// linked folder.
    fn elsewhere(&self, path: &Path) -> bool {
        let real = crate::fsutil::realpath_as_far_as_exists(path);
        self.linked.admits(path)
            && !self
                .read
                .iter()
                .any(|dir| overlap(dir, path) || overlap(dir, &real))
    }

    /// Plans a linked folder for the skill `name` when every link of `keep`
    /// names the same folder kept outside the read directories and the
    /// canon (the first such hop on its way: [`hops`]); the real folders of
    /// `keep` hold the same, so they go to the backup. `None` when no link
    /// leads to such a folder; when the links disagree, the entries are left.
    fn register(&self, name: &str, keep: &[Seen], plan: &mut Plan) -> Option<Outcome> {
        let links: Vec<&Seen> = keep.iter().filter(|s| s.link.is_some()).collect();
        if !links.iter().any(|s| self.elsewhere(&s.folder)) {
            return None;
        }
        let chosen: Vec<Option<PathBuf>> = links
            .iter()
            .map(|s| {
                hops(&s.real, &s.folder)
                    .into_iter()
                    .find(|hop| self.elsewhere(hop))
            })
            .collect();
        let first = chosen.first().cloned().flatten();
        let agreed = first
            .as_ref()
            .is_some_and(|first| chosen.iter().all(|c| c.as_ref() == Some(first)));
        let Some(path) = first.filter(|_| agreed) else {
            // Each link by where it leads: the folder it registers, or the
            // folder it reaches when none on its way could be.
            let named: BTreeSet<String> = links
                .iter()
                .zip(&chosen)
                .map(|(s, c)| c.as_ref().unwrap_or(&s.folder).display().to_string())
                .collect();
            let why = format!(
                "its links lead to different folders ({}), and skiman registers one folder per skill; register the one to keep with `skiman linked add <path> --id {name}`, or adopt a copy with `skiman adopt {name} --copy`",
                named.into_iter().collect::<Vec<_>>().join(", ")
            );
            for s in keep {
                plan.left(&s.path, why.clone());
            }
            return Some(Outcome::Left);
        };
        for s in keep.iter().filter(|s| s.link.is_none()) {
            let why = Why::Duplicate {
                name: name.to_owned(),
                disabled: false,
            };
            plan.moves.push(moved(s, why));
        }
        plan.registrations.push(Registration {
            id: name.to_owned(),
            written: root::written_form(self.paths.home(), &path),
            path,
            names: vec![name.to_owned()],
            entries: links.iter().map(|s| s.path.clone()).collect(),
        });
        Some(Outcome::Planned)
    }

    /// Why the copy in `keep` is left instead of copied in as an own skill:
    /// it is a git clone with an `origin`, or `npx skills` recorded where it
    /// installed it from. The reason names the commands that track that
    /// upstream, and the `--copy` that adopts the copy anyway: with
    /// `--from <picked>` when a copy has to be picked, and, when the copy
    /// would take the place of the own skill of that name (`over_own`),
    /// with the `skiman remove` that makes way for the upstream.
    fn upstream(
        &self,
        name: &str,
        keep: &[Seen],
        (picked, over_own): (Option<&Path>, bool),
    ) -> Option<String> {
        let from = picked
            .map(|path| format!(" --from {}", shell_path(path)))
            .unwrap_or_default();
        let copy = format!("or adopt it as an own skill with `skiman adopt {name}{from} --copy`");
        let make_way = if over_own {
            format!("`skiman remove {name} --yes` (the own skill goes to a backup), then ")
        } else {
            String::new()
        };
        // npx keeps the skill's folder in `~/.agents/skills/<name>` (links
        // elsewhere lead there): a record of the name says nothing of
        // another copy.
        let npx_folder = self
            .paths
            .home()
            .join(".agents/skills")
            .join(name)
            .canonicalize()
            .ok();
        let by_npx = keep.iter().any(|s| Some(&s.folder) == npx_folder.as_ref());
        if by_npx && let Some(record) = npx_record(self.paths.home(), name) {
            return Some(format!(
                "`npx skills` installed it from {}; to track that upstream with skiman instead, run {make_way}`{}`, then `npx skills remove -g {name}` (it removes this copy and its links), then `skiman sync`; {copy}",
                record.describe(),
                record.add_command(name)
            ));
        }
        keep.iter().find_map(|s| {
            let clone = clone_of(&s.folder)?;
            Some(format!(
                "it is a git clone of {} at {}; to track that upstream, run {make_way}`{}`, then `skiman adopt {name}` (this clone goes to the backup when it has no changes of its own); {copy}",
                clone.url,
                &clone.commit[..12.min(clone.commit.len())],
                clone.add_command(name)
            ))
        })
    }

    /// Why the files `files` cannot be the own skill `name` at the canon
    /// path `skill`: they break an everyday rule there.
    fn check_copy(&self, name: &str, skill: &str, files: &[SnapshotFile]) -> Result<(), String> {
        let change = crate::change::Change {
            pieces: vec![(
                skill.to_owned(),
                crate::change::Want::Folder(files.to_vec()),
            )],
            command: "adopt",
            save_files: false,
        };
        let tree = WorkingTree::new(self.repo.root());
        let scope = Scope {
            skills: BTreeSet::from([name.to_owned()]),
            consistency: BTreeSet::from([name.to_owned()]),
            ..Scope::default()
        };
        // The plan is made twice; the warnings are printed once, when the
        // canon is written (`write_canon`).
        rules::refuse_write(&change.overlay(&tree), &scope, &|_| false).map_err(|f| f.message)
    }

    /// Plans the copy of `keep`'s content as the own skill `name` (in
    /// `group`), checked with the everyday rules; every entry goes to the
    /// backup. A copy that cannot be read or breaks a rule is left with why.
    fn copy(&self, name: &str, keep: Vec<Seen>, group: Option<&str>, plan: &mut Plan) -> Outcome {
        let skill = skill_path(group, name);
        let checked = keep[0].files.clone().and_then(|files| {
            if let Some(group) = group {
                names::check_group(self.paths, self.repo, group, name).map_err(|f| f.message)?;
            }
            self.check_copy(name, &skill, &files)?;
            Ok(files)
        });
        let files = match checked {
            Ok(files) => files,
            Err(why) => {
                for s in &keep {
                    plan.left(&s.path, why.clone());
                }
                return Outcome::Left;
            }
        };
        plan.copies.push(Copy {
            name: name.to_owned(),
            skill,
            from: keep[0].path.clone(),
            files,
            replaces: false,
        });
        // The first entry, the one `--from` picked, moves last: a run stopped
        // before it moved still finds it where `--from` names it.
        for s in keep.iter().skip(1).chain(keep.first()) {
            plan.moves.push(moved(s, Why::Copied(name.to_owned())));
        }
        Outcome::Planned
    }

    /// Registers the parent folder once instead, when two or more planned
    /// registrations name folders in one parent whose skills, as `linked
    /// add` would read it, are exactly theirs, under the id `linked add`
    /// would give it, when no other planned registration has that id.
    fn merge_registrations(&self, plan: &mut Plan) {
        let mut by_parent: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        for (i, r) in plan.registrations.iter().enumerate() {
            let named_alike = r.path.file_name().is_some_and(|n| *n == *r.id);
            if let (Some(parent), true) = (r.path.parent(), named_alike) {
                by_parent.entry(parent.to_owned()).or_default().push(i);
            }
        }
        let mut ids: BTreeSet<String> = plan.registrations.iter().map(|r| r.id.clone()).collect();
        let mut merged = Vec::new();
        let mut gone = BTreeSet::new();
        for (parent, members) in by_parent.into_iter().filter(|(_, m)| m.len() > 1) {
            let names: BTreeSet<String> = members
                .iter()
                .map(|&i| plan.registrations[i].id.clone())
                .collect();
            let id = crate::commands::linked::default_id(&parent);
            if linked::invalid_id(&id).is_some() || ids.contains(&id) || !self.elsewhere(&parent) {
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
                gone.extend(members.iter().copied());
                ids.insert(id.clone());
                merged.push(Registration {
                    written: root::written_form(self.paths.home(), &parent),
                    path: parent,
                    names: names.into_iter().collect(),
                    entries: members
                        .iter()
                        .flat_map(|&i| plan.registrations[i].entries.clone())
                        .collect(),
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
    /// registration that works now. What else this run planned for its
    /// skills (their real folders to the backup) is left with it.
    fn check_registrations(&self, plan: &mut Plan) {
        while let Some((id, why)) = self.refused_registration(&plan.registrations) {
            let at = plan
                .registrations
                .iter()
                .position(|r| r.id == id)
                .expect("a planned registration");
            let gone = plan.registrations.remove(at);
            for name in &gone.names {
                let why = format!("skill {name} is not registered: {why}");
                plan.withdraw(name, &why);
            }
            for entry in &gone.entries {
                plan.left(entry, format!("{} is not registered: {why}", gone.written));
            }
        }
    }

    /// The first planned registration of `registrations` that fails, and
    /// why: its id is taken, its folder is not read as one holding exactly
    /// its skills, or adding it breaks a registration that works now.
    fn refused_registration(&self, registrations: &[Registration]) -> Option<(String, String)> {
        for r in registrations {
            if let Some(entry) = self.manifest.linked().into_iter().find(|e| e.id == r.id) {
                let at = entry.path.unwrap_or_else(|m| m.path.unwrap_or_default());
                return Some((
                    r.id.clone(),
                    format!(
                        "another linked folder, [linked.{}] at {at}, has the id `{}`; register this one under another id with `skiman linked add {} --id <id>`, or, if that folder is gone for good, run `skiman linked remove {}` and adopt again",
                        r.id,
                        r.id,
                        shell_path(&r.path),
                        r.id
                    ),
                ));
            }
        }
        let text = |tables: &[&Registration]| {
            let tables: Vec<(&str, &Path)> = tables
                .iter()
                .map(|r| (r.id.as_str(), r.path.as_path()))
                .collect();
            self.with_tables(&tables)
        };
        let read = |text: &str| {
            let candidate = Manifest::parse(text).ok()?;
            Some(Linked::read(self.paths.home(), self.repo, &candidate))
        };
        let all: Vec<&Registration> = registrations.iter().collect();
        let first = registrations.first()?;
        let cannot = || {
            Some((
                first.id.clone(),
                "skiman.toml cannot take its table".to_owned(),
            ))
        };
        let Some(all_text) = text(&all) else {
            return cannot();
        };
        // It must pass the rules `linked add` checks before it writes; a
        // file that breaks one takes no table.
        if let Err(refusal) = crate::commands::linked::check_manifest(self.repo, &all_text) {
            return Some((first.id.clone(), refusal.message));
        }
        let Some(together) = read(&all_text) else {
            return cannot();
        };
        for r in registrations {
            let folder = together.folders.iter().find(|f| f.id == r.id)?;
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
        // Nor may a registration that works now break: name the planned one
        // that breaks it on its own.
        let (broken, why) = together.broken_since(&self.linked)?;
        let culprit = registrations
            .iter()
            .find(|r| {
                text(&[r])
                    .and_then(|alone| read(&alone))
                    .is_some_and(|alone| alone.broken_since(&self.linked).is_some())
            })
            .unwrap_or(first);
        Some((
            culprit.id.clone(),
            format!("it would break linked folder `{broken}` ({why})"),
        ))
    }

    /// The canon's `skiman.toml` with a `[linked.<id>]` table for each of
    /// `tables`; `None` when an id is taken, twice in `tables` or in the
    /// file, or the file cannot take one.
    fn with_tables(&self, tables: &[(&str, &Path)]) -> Option<String> {
        let file = self.repo.manifest_file();
        let mut text = crate::fsutil::read_text(&file).ok()?.unwrap_or_default();
        let mut ids = BTreeSet::new();
        for (id, path) in tables {
            if !ids.insert(*id) || self.manifest.linked().iter().any(|e| e.id == *id) {
                return None;
            }
            let written = root::written_form(self.paths.home(), path);
            text = manifest::with_linked(&text, id, &written).ok()?;
        }
        Some(text)
    }
}

/// Whether the paths `a` and `b` name one entry: the same path, or the
/// same name in the same folder once each folder is resolved (a tool
/// directory reached through a link, or typed in another case).
fn same_entry(a: &Path, b: &Path) -> bool {
    let spelled = |p: &Path| {
        let folder = p.parent()?.canonicalize().ok()?;
        Some(folder.join(p.file_name()?))
    };
    a == b || spelled(a).is_some_and(|a| spelled(b) == Some(a))
}

/// Whether a `--from` whose copy is gone was settled already: the skill
/// is in the canon or a linked folder, and every copy left holds what it
/// holds. An adopt stopped part-way moved the picked copy; the rest are
/// duplicates. A copy that differs is never moved on the strength of a
/// pick that is gone.
fn settled_by(seen: &[Seen], existing: Option<&Existing>) -> bool {
    existing.is_some_and(|existing| seen.iter().all(|s| existing.held_by(s)))
}

/// The copy `--from` picked of a skill.
enum Picked {
    /// The skill the canon or a linked folder has; the entry `--from`
    /// named, when it holds the same.
    Existing(Option<PathBuf>),
    /// This entry of the name.
    Entry(usize),
}

/// What `from` picks among the entries `seen` of the skill `name` and the
/// skill the canon or a linked folder has. Refuses (exit 1) what picks no
/// copy, a tool whose directories hold copies that differ, a copy that
/// cannot be read, and an entry picked over a third-party or linked skill
/// (adopt never writes over those).
fn pick(
    name: &str,
    (seen, settled): (&[Seen], &[PathBuf]),
    existing: Option<&Existing>,
    from: &Keep,
    paths: &Paths,
) -> Result<Picked, Failure> {
    let refused = |why: String| Failure::refused(format!("{why}; nothing was changed"));
    let entry = match from {
        Keep::Tool(id) => {
            let tool = crate::tools::TOOLS
                .iter()
                .find(|t| t.id == *id)
                .expect("--from takes only known tool ids");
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
            // An equivalent link there is the skill's own folder already:
            // an adopt that stopped after registering it picked it.
            let settled_there = settled
                .iter()
                .any(|real| real.parent().is_some_and(|p| dirs.iter().any(|d| d == p)));
            if held.is_empty() && settled_there && existing.is_some() {
                return Ok(Picked::Existing(None));
            }
            let Some(&first) = held.first() else {
                if settled_by(seen, existing) {
                    return Ok(Picked::Existing(None));
                }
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
        Keep::Path(given) => {
            let real = given.canonicalize().ok();
            if let Some(existing) = existing
                && real.is_some()
                && existing.dir.canonicalize().ok() == real
            {
                return Ok(Picked::Existing(None));
            }
            if existing.is_some() && settled.iter().any(|real| same_entry(real, given)) {
                return Ok(Picked::Existing(None));
            }
            let found = seen
                .iter()
                .position(|s| same_entry(&s.path, given) || same_entry(&s.real, given));
            let Some(found) = found else {
                // Only a path that is gone was a copy an adopt stopped
                // part-way moved; one that is there is no copy of the skill.
                let gone = std::fs::symlink_metadata(given).is_err();
                if gone && settled_by(seen, existing) {
                    return Ok(Picked::Existing(None));
                }
                let mut copies: Vec<String> =
                    seen.iter().map(|s| s.path.display().to_string()).collect();
                if let Some(existing) = existing {
                    copies.push(existing.dir.display().to_string());
                }
                let listed = match copies.is_empty() {
                    true => String::new(),
                    false => format!("; its copies are: {}", copies.join(", ")),
                };
                return Err(refused(format!(
                    "{} is no copy of skill {name}{listed}",
                    given.display()
                )));
            };
            found
        }
    };
    if let Err(why) = &seen[entry].files
        && (existing.is_some() || seen[entry].link.is_none())
    {
        return Err(refused(format!(
            "{} cannot be read: {why}",
            seen[entry].path.display()
        )));
    }
    let Some(existing) = existing else {
        return Ok(Picked::Entry(entry));
    };
    if existing.held_by(&seen[entry]) {
        return Ok(Picked::Existing(Some(seen[entry].path.clone())));
    }
    match existing.kind {
        Kind::Own(_) => Ok(Picked::Entry(entry)),
        Kind::ThirdParty => Err(refused(format!(
            "skill {name} is a third-party skill, and adopt never writes over it; copy the changes you want from {} into {} (they become local modifications), then run `skiman adopt {name} --from {}`",
            seen[entry].path.display(),
            existing.dir.display(),
            shell_path(&existing.dir)
        ))),
        Kind::Linked => Err(refused(format!(
            "skill {name} is a linked skill in {}, which skiman never writes; copy the changes you want into it there, then run `skiman adopt {name} --from {}`",
            existing.dir.display(),
            shell_path(&existing.dir)
        ))),
    }
}

/// The move of `s`, a link or a folder whose content was read.
fn moved(s: &Seen, why: Why) -> Move {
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
        picked: false,
    }
}

/// The device and inode of the folder `dir`, a realpath.
pub fn dir_id(dir: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(dir).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

/// The paths `path` passes through ([`move_order::resolution`], which
/// keeps every link and every folder a `..` leaves), each also spelled as
/// it is on disk with no link followed ([`spelled`]), and every link met
/// on the way spelled so ([`resolve`]): a path typed in another letter case
/// than the entry it passes through still counts as passing through it,
/// the link included.
fn on_disk_resolution(path: &Path) -> Vec<PathBuf> {
    let mut hops = move_order::resolution(path);
    let resolved = resolve(path);
    let more: Vec<PathBuf> = hops
        .iter()
        .map(|hop| spelled(hop))
        .chain(resolved.links)
        .chain([resolved.path])
        .collect();
    for hop in more {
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
        // Spelled as on disk: two links typing one folder in other cases agree.
        let hop = spelled(&hop);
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
