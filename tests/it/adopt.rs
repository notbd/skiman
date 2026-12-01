//! `skiman adopt [<name>...]`: bring the foreign skills of the tool
//! directories in, each the way it fits, moving the originals to a backup.
//! The whole-machine cases (linked folders, duplicates, dangling links,
//! extra skill directories, `--from`) are in `adopt_all.rs`.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use snapbox::str;

use crate::support::{
    Sandbox, Tool, assert_each_kill_finishes, assert_symlink, check_is_clean, exists, init,
    is_executable, only_backup, read, skill_md, tree, write,
};

/// The whole canon except `.git`, every tool directory and the
/// backups, to prove a command changed nothing.
fn world(sandbox: &Sandbox) -> Vec<std::collections::BTreeMap<PathBuf, String>> {
    let repo = sandbox.canon();
    let mut world = vec![
        tree(repo.join("skills")),
        tree(repo.join("upstream")),
        tree(repo.join(".skiman/tmp")),
        tree(sandbox.state_home().join("skiman/backups")),
        [repo.join("skiman.toml"), repo.join("skiman.lock")]
            .iter()
            .map(|f| (f.clone(), std::fs::read_to_string(f).unwrap_or_default()))
            .collect(),
    ];
    world.extend(Tool::ALL.iter().map(|t| tree(sandbox.tool_dir(*t))));
    world
}

fn assert_linked(sandbox: &Sandbox, name: &str) {
    let target = sandbox.canon().join("skills").join(name);
    for tool in Tool::ALL {
        assert_symlink(sandbox.tool_dir(tool).join(name), &target, &target);
    }
}

/// A foreign skill folder `notes` in Claude Code's tool directory, made
/// after `init`, so it is foreign.
fn foreign_notes(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox.tool_dir(Tool::ClaudeCode).join("notes");
    // Another name in the frontmatter: adopt rewrites the name line.
    write(dir.join("SKILL.md"), skill_md("my-notes"));
    write(dir.join("scripts/run.sh"), "#!/bin/sh\necho run\n");
    std::fs::set_permissions(
        dir.join("scripts/run.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    write(dir.join(".DS_Store"), "finder");
    write(dir.join(".git/HEAD"), "ref: refs/heads/main\n");
    dir
}

#[test]
fn adopt_of_a_foreign_folder_copies_it_backs_up_the_original_and_links_the_copy() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let original = foreign_notes(&sandbox);
    let original_tree = tree(&original);

    sandbox
        .skiman_confined()
        .args(["adopt", "notes", "--from", "claude-code", "--yes"])
        .assert()
        .code(0)
        .stdout_eq(str![[r#"
created [..]/canon/skills/notes
moved [..]/home/.claude/skills/notes to [..]/state/skiman/backups/[..]/claude-code/notes
linked [..]/home/.claude/skills/notes
linked [..]/home/.agents/skills/notes
linked [..]/home/.gemini/config/skills/notes

"#]])
        .stderr_eq("");

    let copy = sandbox.canon().join("skills/notes");
    assert_eq!(
        read(copy.join("SKILL.md")),
        skill_md("my-notes").replace("name: my-notes", "name: notes"),
        "only the name line is rewritten"
    );
    assert!(is_executable(copy.join("scripts/run.sh")));
    assert!(
        !exists(copy.join(".DS_Store")),
        "never copied into the canon"
    );
    assert!(
        !exists(copy.join(".git")),
        "a .git folder is not skill content"
    );
    // The original, `.DS_Store` and `.git` included, is in the backup.
    let backup = only_backup(&sandbox);
    assert_eq!(tree(backup.join("claude-code/notes")), original_tree);
    assert_linked(&sandbox, "notes");
    check_is_clean(&sandbox);
}

#[test]
fn adopt_copy_of_a_foreign_symlink_moves_the_link_as_a_link_and_never_touches_its_target() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let target = sandbox.home().join("elsewhere/ext-skill");
    write(target.join("SKILL.md"), skill_md("ext"));
    write(target.join("reference.md"), "# Reference\n");
    let link = sandbox.tool_dir(Tool::Codex).join("ext");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let target_before = tree(&target);

    sandbox
        .skiman()
        .args(["adopt", "ext", "--copy", "--yes"])
        .assert()
        .code(0)
        .stdout_eq(str![[r#"
created [..]/canon/skills/ext
moved [..]/home/.agents/skills/ext to [..]/state/skiman/backups/[..]/codex/ext
linked [..]/home/.claude/skills/ext
linked [..]/home/.agents/skills/ext
linked [..]/home/.gemini/config/skills/ext

"#]])
        .stderr_eq("");

    let backup = only_backup(&sandbox);
    assert_eq!(
        std::fs::read_link(backup.join("codex/ext")).unwrap(),
        target,
        "the backup holds the link itself"
    );
    assert_eq!(tree(&target), target_before, "the link target is untouched");
    assert_eq!(
        read(sandbox.canon().join("skills/ext/reference.md")),
        "# Reference\n"
    );
    assert_linked(&sandbox, "ext");
    check_is_clean(&sandbox);
}

#[test]
fn adopt_leaves_every_name_conflict_and_changes_nothing() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let repo = sandbox.canon();
    for name in [
        "dangling", "tabled", "locked", "snapped", "Bad_Name", "synced",
    ] {
        write(
            sandbox
                .tool_dir(Tool::ClaudeCode)
                .join(name)
                .join("SKILL.md"),
            skill_md(name),
        );
    }
    std::fs::create_dir_all(repo.join("skills")).unwrap();
    std::os::unix::fs::symlink("/nowhere", repo.join("skills/dangling")).unwrap();
    let mut manifest = read(repo.join("skiman.toml"));
    manifest.push_str("\n[skills.tabled]\nenabled = false\n");
    std::fs::write(repo.join("skiman.toml"), manifest).unwrap();
    write(
        repo.join("skiman.lock"),
        format!(
            "version = 1\n\n[skills.locked]\nsnapshot = \"sha256:{}\"\n",
            "0".repeat(64)
        ),
    );
    write(repo.join("upstream/snapped/SKILL.md"), skill_md("snapped"));
    let before = world(&sandbox);

    for (name, message) in [
        ("dangling", "skills/dangling already exists"),
        ("tabled", "skiman.toml already has a [skills.tabled] table"),
        ("locked", "skiman.lock already has an entry for locked"),
        ("snapped", "upstream/snapped already exists"),
        ("Bad_Name", "is not a valid skill name"),
    ] {
        let assert = sandbox
            .skiman()
            .args(["adopt", name, "--yes"])
            .assert()
            .code(3)
            .stdout_eq("");
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
        assert!(stderr.contains(message), "{name}: {stderr}");
        assert!(
            stderr.contains("rename or move the foreign entry") && stderr.contains("by hand"),
            "{name}: {stderr}"
        );
        assert_eq!(world(&sandbox), before, "{name} changed something");
    }
    // A folder in place of skiman's own link to its manual: a reserved name.
    let manual = sandbox.tool_dir(Tool::ClaudeCode).join("skiman-manual");
    std::fs::remove_file(&manual).unwrap();
    write(manual.join("SKILL.md"), skill_md("skiman-manual"));
    let assert = sandbox
        .skiman()
        .args(["adopt", "skiman-manual", "--yes"])
        .assert()
        .code(3);
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
    assert!(stderr.contains("is a reserved skill name"), "{stderr}");
    std::fs::remove_dir_all(&manual).unwrap();
    sandbox.skiman().arg("sync").assert().code(0);
    // claude.ai sync keeps `synced`.
    sandbox
        .skiman()
        .args(["adopt", "synced", "--yes"])
        .assert()
        .code(3)
        .stderr_eq(str![[r#"
...
warning: [..]/home/.claude/skills/synced: it is managed by another tool; skiman leaves it alone

"#]]);
    assert_eq!(world(&sandbox), before);
}

#[test]
fn adopt_leaves_a_foreign_skill_with_a_symlink_inside_and_changes_nothing() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let dir = sandbox.tool_dir(Tool::ClaudeCode).join("notes");
    write(dir.join("SKILL.md"), skill_md("notes"));
    std::os::unix::fs::symlink("/etc/hosts", dir.join("hosts")).unwrap();
    let before = world(&sandbox);

    let assert = sandbox
        .skiman()
        .args(["adopt", "notes", "--yes"])
        .assert()
        .code(3)
        .stdout_eq("");
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
    assert!(stderr.contains("hosts"), "{stderr}");
    assert!(stderr.contains("symlink"), "{stderr}");
    assert_eq!(world(&sandbox), before);
}

#[test]
fn adopt_leaves_a_foreign_skill_that_breaks_a_rule_and_writes_no_copy() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let dir = sandbox.tool_dir(Tool::ClaudeCode).join("notes");
    let long = "x".repeat(1025);
    write(
        dir.join("SKILL.md"),
        format!("---\nname: notes\ndescription: {long}\n---\n"),
    );
    let before = world(&sandbox);

    sandbox
        .skiman()
        .args(["adopt", "notes", "--yes"])
        .assert()
        .code(3)
        .stdout_eq("")
        .stderr_eq(str![[r#"
warning: [..]/home/.claude/skills/notes: refusing to write content that breaks the rules:
  skills/notes/SKILL.md:3: description-length: [..]

"#]]);
    assert_eq!(world(&sandbox), before);
}

#[test]
fn files_inside_a_dot_git_folder_do_not_count_toward_the_file_limit() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let dir = sandbox.tool_dir(Tool::ClaudeCode).join("notes");
    write(dir.join("SKILL.md"), skill_md("notes"));
    write(dir.join("reference.md"), "# Reference\n");
    write(dir.join("scripts/run.sh"), "echo run\n");
    for i in 0..2000 {
        write(dir.join(format!(".git/objects/{:02x}/{i}", i % 256)), "x");
    }

    sandbox
        .skiman()
        .args(["adopt", "notes", "--from", "claude-code", "--yes"])
        .assert()
        .code(0);

    let copy = sandbox.canon().join("skills/notes");
    assert!(copy.join("reference.md").is_file());
    assert!(copy.join("scripts/run.sh").is_file());
    assert!(!exists(copy.join(".git")));
}

#[test]
fn adopt_leaves_a_foreign_skill_over_the_file_limit_and_changes_nothing() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let dir = sandbox.tool_dir(Tool::ClaudeCode).join("notes");
    write(dir.join("SKILL.md"), skill_md("notes"));
    for i in 0..1000 {
        write(dir.join(format!("many/{i}.md")), "x");
    }
    let before = world(&sandbox);

    sandbox
        .skiman()
        .args(["adopt", "notes", "--yes"])
        .assert()
        .code(3)
        .stdout_eq("")
        .stderr_eq(str![[r#"
warning: [..]/home/.claude/skills/notes: [..]/home/.claude/skills/notes holds more than 1000 files; a skill may hold at most 1000

"#]]);
    assert_eq!(world(&sandbox), before);
}

#[test]
fn adopt_whose_original_cannot_be_moved_exits_4_and_finishes_when_run_again() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let original = foreign_notes(&sandbox);
    let tool_dir = sandbox.tool_dir(Tool::ClaudeCode);
    std::fs::set_permissions(&tool_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let output = sandbox
        .skiman()
        .args(["adopt", "notes", "--from", "claude-code", "--yes"])
        .output()
        .unwrap();
    std::fs::set_permissions(&tool_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains(&format!(
            "cannot move {} to the backup: ",
            original.display()
        )),
        "{stderr}"
    );
    assert!(
        stderr.ends_with("run the same command again to finish it\n"),
        "{stderr}"
    );
    assert!(sandbox.canon().join("skills/notes/SKILL.md").is_file());
    assert!(original.join("SKILL.md").is_file(), "the original stays");

    sandbox
        .skiman()
        .args(["adopt", "notes", "--from", "claude-code", "--yes"])
        .assert()
        .code(0);
    let backup = only_backup(&sandbox);
    assert!(backup.join("claude-code/notes/SKILL.md").is_file());
    assert_linked(&sandbox, "notes");
    check_is_clean(&sandbox);
}

#[test]
fn with_an_unwritable_backups_folder_adopt_stops_and_changes_nothing() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let original = foreign_notes(&sandbox);
    let backups = sandbox.state_home().join("skiman/backups");
    std::fs::create_dir_all(&backups).unwrap();
    std::fs::set_permissions(&backups, std::fs::Permissions::from_mode(0o555)).unwrap();
    let before = world(&sandbox);

    let output = sandbox
        .skiman()
        .args(["adopt", "notes", "--from", "claude-code", "--yes"])
        .output()
        .unwrap();
    std::fs::set_permissions(&backups, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(output.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("cannot create a backup folder in")
            && stderr.contains("nothing was changed"),
        "{stderr}"
    );
    assert!(!exists(sandbox.canon().join("skills/notes")));
    assert!(original.join("SKILL.md").is_file(), "the original stays");
    assert_eq!(world(&sandbox), before);
}

#[test]
fn without_a_terminal_adopt_needs_yes() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    foreign_notes(&sandbox);
    let before = world(&sandbox);

    sandbox
        .skiman()
        .args(["adopt", "notes", "--from", "claude-code"])
        .assert()
        .code(2)
        .stdout_eq("")
        .stderr_eq(str![[r#"
error: missing flag without a terminal: --yes

"#]]);
    assert_eq!(world(&sandbox), before);
}

#[test]
fn with_a_terminal_adopt_shows_the_plan_and_asks() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    foreign_notes(&sandbox);
    let before = world(&sandbox);

    let mut pty = sandbox.skiman_pty(["adopt"]);
    let shown = pty.expect("Adopt? [y/N] ");
    assert!(
        shown.contains("copy ~/.claude/skills/notes to skills/notes as own skill notes")
            && shown.contains(
                "move ~/.claude/skills/notes to the backup: copied into the canon as notes"
            ),
        "{shown}"
    );
    pty.send_line("n");
    let (code, rest) = pty.wait();
    assert_eq!(code, 1, "{rest}");
    assert!(rest.contains("not adopted; nothing was changed"), "{rest}");
    assert_eq!(world(&sandbox), before);

    let mut pty = sandbox.skiman_pty(["adopt", "notes", "--from", "claude-code"]);
    pty.expect("Adopt? [y/N] ");
    pty.send_line("y");
    let (code, rest) = pty.wait();
    assert_eq!(code, 0, "{rest}");
    assert_linked(&sandbox, "notes");
}

#[test]
fn adopt_refuses_a_missing_name_leaves_a_named_non_skill_and_has_nothing_to_do_for_an_owned_one() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    sandbox
        .skiman()
        .args(["new", "mine", "-d", "Mine"])
        .assert()
        .code(0);
    write(
        sandbox.tool_dir(Tool::ClaudeCode).join("plain/README.md"),
        "no SKILL.md here\n",
    );
    let before = world(&sandbox);

    sandbox
        .skiman()
        .args(["adopt", "absent", "--yes"])
        .assert()
        .code(1)
        .stdout_eq("")
        .stderr_eq(str![[r#"
error: no tool directory or extra skill directory has an entry `absent`; nothing was changed

"#]]);
    sandbox
        .skiman()
        .args(["adopt", "plain", "--yes"])
        .assert()
        .code(3)
        .stderr_eq(str![[r#"
warning: [..]/home/.claude/skills/plain: it is not a skill folder (a folder, or a link to one, holding SKILL.md)

"#]]);
    sandbox
        .skiman()
        .args(["adopt", "mine", "--yes"])
        .assert()
        .code(0)
        .stdout_eq("nothing to adopt\n");
    sandbox
        .skiman()
        .args(["adopt", "notes", "--from", "cursor", "--yes"])
        .assert()
        .code(2);
    assert_eq!(world(&sandbox), before);
}

/// `skiman adopt notes --from claude-code --yes` running the shell command
/// `run` between the confirmation and the canon lock (debug builds only).
fn adopt_with_hook(sandbox: &Sandbox, run: &str) -> std::process::Output {
    sandbox
        .skiman()
        .args(["adopt", "notes", "--from", "claude-code", "--yes"])
        .env("SKIMAN_TEST_HOOK", "adopt:confirmed")
        .env("SKIMAN_TEST_HOOK_RUN", run)
        .output()
        .unwrap()
}

#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn an_original_changed_or_moved_after_the_confirmation_refuses_adopt_and_changes_nothing() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let original = foreign_notes(&sandbox);
    let before = world(&sandbox);
    let skill_md_path = original.join("SKILL.md");
    let output = adopt_with_hook(
        &sandbox,
        &format!(
            "echo 'Edited while adopt waited.' >> '{}'",
            skill_md_path.display()
        ),
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("nothing was changed"), "{stderr}");
    assert!(read(&skill_md_path).ends_with("Edited while adopt waited.\n"));
    write(&skill_md_path, skill_md("my-notes"));
    assert_eq!(world(&sandbox), before, "{stderr}");

    let moved = sandbox.home().join("elsewhere");
    let output = adopt_with_hook(
        &sandbox,
        &format!("mv '{}' '{}'", original.display(), moved.display()),
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    std::fs::rename(&moved, &original).unwrap();
    assert_eq!(world(&sandbox), before, "{stderr}");
}

/// Killed at any step, an adopt finishes when run again: a `skills/<name>`
/// that holds the copy does not take the name.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn an_adopt_killed_at_any_step_finishes_when_run_again() {
    assert_each_kill_finishes(
        |sandbox| {
            init(sandbox);
            foreign_notes(sandbox);
            ["adopt", "notes", "--from", "claude-code", "--yes"]
                .map(String::from)
                .to_vec()
        },
        &[
            "adopt:write:skills/notes",
            "adopt:copied",
            "adopt:move:claude-code/notes",
        ],
    );
}

/// A foreign folder that holds what an installed third-party skill of the
/// same name holds is a duplicate: it goes to the backup, and the skill's
/// link takes its place.
#[test]
fn adopt_of_a_copy_of_an_installed_third_party_skill_moves_it_to_the_backup() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let up = sandbox.upstream("acme/pdf");
    up.write("SKILL.md", skill_md("pdf"))
        .write("reference.md", "# Reference\n");
    up.commit("v1");
    sandbox
        .skiman()
        .args(["add", "acme/pdf", "--yes"])
        .assert()
        .code(0);
    let entry = sandbox.tool_dir(Tool::ClaudeCode).join("pdf");
    std::fs::remove_file(&entry).unwrap();
    for file in ["SKILL.md", "reference.md"] {
        let text = read(sandbox.canon().join("skills/pdf").join(file));
        write(entry.join(file), text);
    }
    let copy = tree(&entry);

    sandbox
        .skiman()
        .args(["adopt", "pdf", "--yes"])
        .assert()
        .code(0)
        .stdout_eq(str![[r#"
moved [..]/home/.claude/skills/pdf to [..]/state/skiman/backups/[..]/claude-code/pdf
linked [..]/home/.claude/skills/pdf

"#]])
        .stderr_eq("");
    assert_eq!(tree(only_backup(&sandbox).join("claude-code/pdf")), copy);
    assert_linked(&sandbox, "pdf");
}
