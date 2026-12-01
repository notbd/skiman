//! `skiman adopt [<name>...]`: bring every foreign skill in the tool and
//! extra skill directories under skiman, each the way [`crate::foreign`]
//! decides (ADR 0014), and move dangling links to a backup. Shows the plan
//! and asks once; under the canon lock it makes the plan again and refuses
//! when it differs. Then it writes the canon (`/linked/` in `.gitignore`
//! when it registers a linked folder, own skills, then `skiman.toml`),
//! moves each entry to the backup while it is still what the plan read,
//! and syncs. Never
//! commits. A run stopped part-way finishes when it is run again: a copy
//! in place makes its originals duplicates, and a registration makes its
//! links equivalent.

use std::path::{Path, PathBuf};

use crate::Exit;
use crate::backup::Backups;
use crate::canon::Canon;
use crate::canon_lock::CanonLock;
use crate::change::{self, Change, Want};
use crate::commands::linked::{ignore_linked, write_manifest};
use crate::commands::{confirm, has_terminal};
use crate::failure::{Failure, finish};
use crate::foreign::{Keep, Left, Move, Plan, Registration, Request, Was, Why, dir_id, read_copy};
use crate::manifest;
use crate::paths::Paths;
use crate::project::root;
use crate::rules;
use crate::sync::{self, Output};
use crate::test_hook;
use crate::tools::TOOLS;
use crate::tree::WorkingTree;

/// The command line of `skiman adopt`.
pub struct Args {
    pub names: Vec<String>,
    pub from: Option<String>,
    pub group: Option<String>,
    pub copy: bool,
    pub dry_run: bool,
    pub yes: bool,
}

pub fn run(args: Args) -> Exit {
    finish(adopt(args))
}

fn adopt(args: Args) -> Result<Exit, Failure> {
    let one_name = |flag: &str| {
        Failure::usage(format!(
            "{flag} needs exactly one skill name: skiman adopt <name> {flag} ..."
        ))
    };
    if args.from.is_some() && args.names.len() != 1 {
        return Err(one_name("--from"));
    }
    if args.names.is_empty() && args.copy {
        return Err(Failure::usage(
            "--copy needs the names of the skills to copy: skiman adopt <name>... --copy",
        ));
    }
    if args.names.is_empty() && args.group.is_some() {
        return Err(Failure::usage(
            "--group needs the names of the skills to put in it: skiman adopt <name>... --group <group>",
        ));
    }
    if !args.yes && !args.dry_run && !has_terminal() {
        return Err(Failure::usage("missing flag without a terminal: --yes"));
    }
    let paths = Paths::from_env()?;
    let repo = Canon::from_config(&paths)?;
    let request = Request {
        names: args.names.clone(),
        from: args
            .from
            .as_deref()
            .map(|from| parse_from(&paths, from))
            .transpose()?,
        group: args.group.clone(),
        copy: args.copy,
    };
    let plan = Plan::make(&paths, &repo, &request)?;
    if args.dry_run {
        print_plan(paths.home(), &plan);
        return Ok(left_exit(&plan.left));
    }
    if !args.yes && !plan.is_empty() {
        print_plan(paths.home(), &plan);
        if !confirm("Adopt? [y/N] ")? {
            return Err(Failure::refused("not adopted; nothing was changed"));
        }
    }

    test_hook::at("adopt", "confirmed");
    let lock = CanonLock::wait(&paths, &repo)?;
    // An installer may have changed a directory, or another command the
    // canon, while adopt waited.
    if Plan::make(&paths, &repo, &request)? != plan {
        return Err(Failure::refused(
            "the tool directories or the canon changed after adopt read them; nothing was changed, run adopt again",
        ));
    }
    if plan.is_empty() && plan.left.is_empty() {
        out!("nothing to adopt");
    }
    let mut backups = Backups::new(&paths);
    if !plan.is_empty() {
        let nothing = |e| Failure::operational(format!("{e}; nothing was changed"));
        backups.dir().map_err(nothing)?;
    }
    write_canon(&repo, &lock, &plan, &mut backups)?;
    let mut left = plan.left.clone();
    for entry in &plan.moves {
        test_hook::at("adopt", &format!("move:{}", entry.backup.display()));
        if !is_as_read(entry) {
            left.push(Left {
                path: entry.path.clone(),
                why: "it changed after adopt read it, so it stays; run adopt again".to_owned(),
            });
            continue;
        }
        let moved = backups.move_in(&entry.real, &entry.backup).map_err(|e| {
            change::stopped(Failure::operational(format!(
                "cannot move {} to the backup: {e}",
                entry.path.display()
            )))
        })?;
        out!("moved {} to {}", entry.path.display(), moved.display());
    }
    test_hook::at("adopt", "moved");
    // What adopt left it reports itself, with why; sync says no more of it.
    let said: Vec<PathBuf> = left.iter().map(|item| item.path.clone()).collect();
    let (synced, _) = sync::run_with(&paths, &repo, &lock, Output::Normal, None, &said);
    for item in &left {
        err!("warning: {}: {}", item.path.display(), item.why);
    }
    Ok(synced.combine(left_exit(&left)))
}

/// Exit 3 when something is left; 0 otherwise.
fn left_exit(left: &[Left]) -> Exit {
    if left.is_empty() {
        Exit::Success
    } else {
        Exit::NeedsAttention
    }
}

/// `--from`: an agent tool's id, or a path (relative to the current folder).
fn parse_from(paths: &Paths, from: &str) -> Result<Keep, Failure> {
    if let Some(tool) = TOOLS.iter().find(|tool| tool.id == from) {
        return Ok(Keep::Tool(tool.id));
    }
    let cwd = std::env::current_dir()
        .map_err(|e| Failure::operational(format!("cannot read the current directory: {e}")))?;
    let path = root::given(paths.home(), &cwd, Path::new(from));
    // A path an adopt stopped part-way may have moved already is still a
    // path; a bare word that is no tool id and names nothing is a typo.
    let path_like = from.contains('/') || from.starts_with('.') || from.starts_with('~');
    if !path_like && std::fs::symlink_metadata(&path).is_err() {
        let ids: Vec<&str> = TOOLS.iter().map(|tool| tool.id).collect();
        return Err(Failure::usage(format!(
            "--from `{from}` is neither an agent tool id (known: {}) nor an existing path",
            ids.join(", ")
        )));
    }
    Ok(Keep::Path(path))
}

/// Writes the canon for `plan`: `/linked/` in `.gitignore` first when it
/// registers linked folders, then every own skill, then the tables in
/// `skiman.toml`.
/// Each piece already in place is kept, so a run stopped part-way
/// finishes.
fn write_canon(
    repo: &Canon,
    lock: &CanonLock,
    plan: &Plan,
    backups: &mut Backups,
) -> Result<(), Failure> {
    // Checked before anything is written: a `.gitignore` that cannot take
    // `/linked/` refuses the run with nothing changed.
    if !plan.registrations.is_empty() {
        ignore_linked(repo)?;
    }
    if !plan.copies.is_empty() {
        let change = Change {
            pieces: plan
                .copies
                .iter()
                .map(|copy| (copy.skill.clone(), Want::Folder(copy.files.clone())))
                .collect(),
            command: "adopt",
            save_files: false,
        };
        // The rules' warnings on what this run writes, once: the write of
        // `skiman.toml` prints them when the run registers a linked folder.
        if plan.registrations.is_empty() {
            let tree = WorkingTree::new(repo.root());
            rules::warn(&change.overlay(&tree), &|_| false)?;
        }
        change.apply(repo, lock, backups)?;
    }
    test_hook::at("adopt", "copied");
    if plan.registrations.is_empty() {
        return Ok(());
    }
    let file = repo.manifest_file();
    let mut text = crate::fsutil::read_text(&file)?.unwrap_or_default();
    for registration in &plan.registrations {
        text = manifest::with_linked(&text, &registration.id, &registration.written)
            .map_err(Failure::refused_in(&file))?;
    }
    write_manifest(repo, &text, "adopt")?;
    for registration in &plan.registrations {
        out!(
            "registered linked folder {}: {} ({})",
            registration.id,
            registration.written,
            registration.names.join(", ")
        );
    }
    Ok(())
}

/// Whether the entry is still what the plan read: in the same folder (by
/// device and inode, reached through no link: a directory replaced by a
/// link meanwhile could lead into a linked folder), and the same link
/// target, or a folder holding the same files.
fn is_as_read(entry: &Move) -> bool {
    let same_dir = entry.real.parent().is_some_and(|parent| {
        parent.canonicalize().is_ok_and(|real| real == parent) && dir_id(parent) == Some(entry.dir)
    });
    same_dir
        && match &entry.was {
            Was::Link(target) => std::fs::read_link(&entry.real).is_ok_and(|now| now == *target),
            Was::Folder(files) => {
                let name = entry.real.file_name().unwrap_or_default().to_string_lossy();
                std::fs::symlink_metadata(&entry.real).is_ok_and(|m| m.is_dir())
                    && read_copy(&entry.real, &name).is_ok_and(|now| now == *files)
            }
            Was::CutShort => std::fs::symlink_metadata(&entry.real).is_ok(),
        }
}

/// Prints what `plan` does and leaves, paths under HOME with `~`.
fn print_plan(home: &Path, plan: &Plan) {
    let shown = |path: &Path| root::written_form(home, path);
    if plan.is_empty() {
        out!("nothing to adopt");
    }
    for copy in &plan.copies {
        if copy.replaces {
            out!(
                "replace {} with {} (the canon's content goes to the backup)",
                copy.skill,
                shown(&copy.from)
            );
        } else {
            out!(
                "copy {} to {} as own skill {}",
                shown(&copy.from),
                copy.skill,
                copy.name
            );
        }
    }
    for Registration {
        id, written, names, ..
    } in &plan.registrations
    {
        out!(
            "register linked folder {id}: {written} ({}); the links to it stay",
            names.join(", ")
        );
    }
    for entry in &plan.moves {
        let why = match &entry.why {
            Why::Duplicate {
                name,
                disabled: false,
            } => format!("it holds what skill {name} holds"),
            Why::Duplicate {
                name,
                disabled: true,
            } => format!(
                "it holds what skill {name} holds; that skill is disabled in skiman.toml, so it stops loading"
            ),
            Why::Copied(name) => format!("copied into the canon as {name}"),
            Why::NotPicked(name) => format!("another copy of {name} is kept"),
            Why::Dangling { missing } => format!("{} is missing", shown(missing)),
            Why::CutShort => "finishes a move to a backup that was cut short".to_owned(),
        };
        out!("move {} to the backup: {why}", shown(&entry.path));
    }
    if !plan.left.is_empty() {
        out!("left as it is:");
        for item in &plan.left {
            out!("  {}: {}", shown(&item.path), item.why);
        }
    }
}
