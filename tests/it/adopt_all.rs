//! `skiman adopt` over the whole machine (ADR 0014): every road a skill
//! takes into the tool and extra skill directories ends in one settled
//! setup, and settling again changes nothing.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use snapbox::str;

use crate::support::{
    Sandbox, Tool, assert_each_kill_finishes, check_is_clean, exists, init, only_backup, read,
    skill_md, tree, write,
};

/// A skill folder `dir` holding a `SKILL.md` for its own name; `body`
/// makes its content differ from another copy's.
fn skill(dir: &Path, body: &str) -> PathBuf {
    let name = dir.file_name().unwrap().to_str().unwrap();
    write(dir.join("SKILL.md"), format!("{}{body}", skill_md(name)));
    dir.to_path_buf()
}

/// What ego lite does: a stable link `~/.local/share/ego/ego-skills` to the
/// skill in the app's current version, and a link to that stable link in
/// each directory it knows.
fn ego(sandbox: &Sandbox) -> PathBuf {
    let home = sandbox.home();
    skill(
        &home.join("app/Versions/A/Resources/ego-skills/ego-browser"),
        "",
    );
    symlink(
        home.join("app/Versions/A"),
        home.join("app/Versions/Current"),
    )
    .unwrap();
    std::fs::create_dir_all(home.join(".local/share/ego")).unwrap();
    symlink(
        home.join("app/Versions/Current"),
        home.join(".local/share/ego/active_version_dir"),
    )
    .unwrap();
    let stable = home.join(".local/share/ego/ego-skills");
    symlink(
        home.join(".local/share/ego/active_version_dir/Resources/ego-skills/ego-browser"),
        &stable,
    )
    .unwrap();
    link_ego(sandbox);
    stable
}

/// ego lite's links to its stable link, made again as on every app update.
fn link_ego(sandbox: &Sandbox) {
    let stable = sandbox.home().join(".local/share/ego/ego-skills");
    for dir in [
        sandbox.tool_dir(Tool::ClaudeCode),
        sandbox.tool_dir(Tool::Codex),
        sandbox.home().join(".gemini/antigravity-cli/skills"),
    ] {
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("ego-browser");
        let _ = std::fs::remove_file(&link);
        symlink(&stable, link).unwrap();
    }
}

/// A folder of company skills, every one linked by name into two tool
/// directories by a script.
fn company(sandbox: &Sandbox, names: &[&str]) -> PathBuf {
    let dir = sandbox.home().join("work/company/skills");
    for name in names {
        skill(&dir.join(name), "");
        for tool in [Tool::ClaudeCode, Tool::Codex] {
            symlink(dir.join(name), sandbox.tool_dir(tool).join(name)).unwrap();
        }
    }
    dir
}

fn adopt(sandbox: &Sandbox, args: &[&str]) -> (i32, String, String) {
    let output = sandbox.skiman().arg("adopt").args(args).output().unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn manifest(sandbox: &Sandbox) -> String {
    read(sandbox.canon().join("skiman.toml"))
}

#[test]
fn one_adopt_settles_every_road_and_a_second_one_changes_nothing() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let home = sandbox.home();
    let (claude, codex) = (
        sandbox.tool_dir(Tool::ClaudeCode),
        sandbox.tool_dir(Tool::Codex),
    );
    ego(&sandbox);
    company(&sandbox, &["fivec", "fivec-sop"]);
    // `npx skills add -g`: the folder in ~/.agents/skills, a relative link
    // from Claude Code's directory.
    skill(&codex.join("web-design"), "");
    symlink("../../.agents/skills/web-design", claude.join("web-design")).unwrap();
    // A README that said "copy this folder into ~/.claude/skills".
    let notes = skill(&claude.join("notes"), "");
    let notes_tree = tree(&notes);
    // Codex's older skill folder.
    skill(&home.join(".codex/skills/legacy"), "");
    // A link left by a plugin cache that is gone.
    symlink(
        home.join(".claude/plugins/cache/x/1.0/gone"),
        codex.join("gone"),
    )
    .unwrap();

    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 0, "{stdout}{stderr}");
    assert_eq!(stderr, "");
    let manifest = manifest(&sandbox);
    assert!(
        manifest.contains("[linked.ego-browser]\npath = \"~/.local/share/ego/ego-skills\"\n"),
        "the app's stable link, not its versioned folder: {manifest}"
    );
    assert!(
        manifest.contains("[linked.company]\npath = \"~/work/company/skills\"\n"),
        "one registration for a folder whose skills are all linked: {manifest}"
    );
    assert_eq!(
        read(sandbox.canon().join(".gitignore"))
            .lines()
            .filter(|l| *l == "/linked/")
            .count(),
        1
    );
    for name in ["notes", "web-design", "legacy"] {
        let target = sandbox.canon().join("skills").join(name);
        assert!(target.join("SKILL.md").is_file(), "{name}");
        for tool in Tool::ALL {
            assert_eq!(
                std::fs::read_link(sandbox.tool_dir(tool).join(name)).unwrap(),
                target
            );
        }
    }
    let backup = only_backup(&sandbox);
    assert_eq!(tree(backup.join("claude-code/notes")), notes_tree);
    assert!(backup.join("codex/web-design/SKILL.md").is_file());
    assert!(std::fs::read_link(backup.join("claude-code/web-design")).is_ok());
    assert!(backup.join("codex/.codex/skills/legacy/SKILL.md").is_file());
    assert!(std::fs::read_link(backup.join("codex/gone")).is_ok());
    assert!(!exists(home.join(".codex/skills/legacy")));
    // The links ego lite and the script made stay: they read the same folders.
    assert_eq!(
        std::fs::read_link(claude.join("ego-browser")).unwrap(),
        home.join(".local/share/ego/ego-skills")
    );
    assert_eq!(
        std::fs::read_link(claude.join("fivec")).unwrap(),
        home.join("work/company/skills/fivec")
    );
    // Antigravity's own directory gets the links the others had already.
    let gemini = sandbox.tool_dir(Tool::Antigravity);
    assert_eq!(
        std::fs::read_link(gemini.join("fivec")).unwrap(),
        sandbox.canon().join("linked/company/fivec")
    );
    assert_eq!(
        std::fs::read_link(gemini.join("ego-browser")).unwrap(),
        sandbox.canon().join("linked/ego-browser")
    );
    check_is_clean(&sandbox);

    let before = (
        tree(sandbox.canon()),
        tree(home.join(".local/state/skiman/backups")),
    );
    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (0, "nothing to adopt\n", "")
    );
    assert_eq!(
        (
            tree(sandbox.canon()),
            tree(home.join(".local/state/skiman/backups"))
        ),
        before
    );
    sandbox
        .skiman()
        .arg("sync")
        .assert()
        .code(0)
        .stdout_eq("")
        .stderr_eq("");
}

/// An app re-creates its links on every update: they read the folder its
/// registration reads, so neither sync nor the session-start hook says a
/// word, and adopt has nothing to do.
#[test]
fn an_app_that_links_its_skill_again_after_adopt_keeps_sync_and_adopt_quiet() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    ego(&sandbox);
    assert_eq!(adopt(&sandbox, &["--yes"]).0, 0);
    // An update replaces Antigravity's link to the canon with its own too.
    std::fs::remove_file(sandbox.tool_dir(Tool::Antigravity).join("ego-browser")).unwrap();
    symlink(
        sandbox.home().join(".local/share/ego/ego-skills"),
        sandbox.tool_dir(Tool::Antigravity).join("ego-browser"),
    )
    .unwrap();
    link_ego(&sandbox);

    sandbox
        .skiman()
        .arg("sync")
        .assert()
        .code(0)
        .stdout_eq("")
        .stderr_eq("");
    sandbox
        .skiman()
        .args(["sync", "--hook"])
        .assert()
        .code(0)
        .stdout_eq("")
        .stderr_eq("");
    let (code, stdout, stderr) = adopt(&sandbox, &["--dry-run"]);
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (0, "nothing to adopt\n", "")
    );
    let overview = sandbox.skiman().arg("overview").output().unwrap();
    let overview = String::from_utf8(overview.stdout).unwrap();
    assert!(
        !overview.contains("a link skiman did not make"),
        "an equivalent link is no unmanaged skill: {overview}"
    );
}

/// Until adopt runs, sync reports a foreign skill in an extra skill
/// directory, and an equivalent link there says nothing.
#[test]
fn sync_reports_a_foreign_skill_in_an_extra_skill_directory() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    skill(&sandbox.home().join(".codex/skills/legacy"), "");

    sandbox
        .skiman()
        .arg("sync")
        .assert()
        .code(0)
        .stderr_eq(str![[r#"
warning: foreign skill [..]/home/.codex/skills/legacy is not managed by skiman; bring it in with `skiman adopt legacy` (`--dry-run` shows how first)

"#]]);
    // Gemini CLI reads ~/.gemini/skills too, so skiman never takes from it.
    skill(&sandbox.home().join(".gemini/skills/gem"), "");
    let (code, stdout, _) = adopt(&sandbox, &["--dry-run"]);
    assert_eq!(code, 0);
    assert!(!stdout.contains("gem"), "{stdout}");
}

/// The parent folder is registered once only when its skills are exactly
/// the linked ones; otherwise each linked skill is a folder of its own, so
/// no skill the user never linked starts loading.
#[test]
fn a_folder_with_a_skill_nobody_linked_registers_each_linked_skill_alone() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let dir = company(&sandbox, &["alpha", "beta"]);
    skill(&dir.join("draft"), "");

    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 0, "{stdout}{stderr}");
    let manifest = manifest(&sandbox);
    assert!(
        manifest.contains("[linked.alpha]\npath = \"~/work/company/skills/alpha\"\n"),
        "{manifest}"
    );
    assert!(
        manifest.contains("[linked.beta]\npath = \"~/work/company/skills/beta\"\n"),
        "{manifest}"
    );
    assert!(!exists(sandbox.tool_dir(Tool::Antigravity).join("draft")));
}

#[test]
fn links_that_name_different_folders_are_left_with_the_ways_on() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let one = skill(&sandbox.home().join("one/tool"), "");
    let two = sandbox.home().join("two/tool");
    std::fs::create_dir_all(two.parent().unwrap()).unwrap();
    symlink(&one, &two).unwrap();
    symlink(&one, sandbox.tool_dir(Tool::ClaudeCode).join("tool")).unwrap();
    symlink(&two, sandbox.tool_dir(Tool::Codex).join("tool")).unwrap();

    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 3, "{stderr}");
    assert!(
        stderr.contains("its links lead to different folders")
            && stderr.contains("skiman linked add <path> --id tool")
            && stderr.contains("skiman adopt tool --copy"),
        "{stderr}"
    );
    assert!(!manifest(&sandbox).contains("[linked"));

    let (code, stdout, stderr) = adopt(&sandbox, &["tool", "--copy", "--yes"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(sandbox.canon().join("skills/tool/SKILL.md").is_file());
    assert!(
        one.join("SKILL.md").is_file(),
        "the folder stays where it is"
    );
}

/// A link whose target is missing under HOME is junk; one whose target is
/// missing elsewhere may be on a volume that is not mounted, and one that
/// loops is no target at all: those are left.
#[test]
fn only_a_link_whose_target_is_missing_under_home_goes_to_the_backup() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let claude = sandbox.tool_dir(Tool::ClaudeCode);
    symlink(sandbox.home().join("gone/skill"), claude.join("gone")).unwrap();
    symlink("/Volumes/skiman-test-unmounted/skill", claude.join("away")).unwrap();
    symlink("loop", claude.join("loop")).unwrap();
    symlink(sandbox.home().join("nowhere"), claude.join(".hidden")).unwrap();

    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 3, "{stdout}{stderr}");
    assert!(std::fs::read_link(only_backup(&sandbox).join("claude-code/gone")).is_ok());
    assert!(!exists(claude.join("gone")) && std::fs::read_link(claude.join("gone")).is_err());
    for (name, why) in [
        ("away", "is missing, outside your home folder"),
        ("loop", "it is a loop of links"),
    ] {
        assert!(
            std::fs::read_link(claude.join(name)).is_ok(),
            "{name} stays"
        );
        let line = format!("{}: ", claude.join(name).display());
        assert!(
            stderr.contains(&line) && stderr.contains(why),
            "{name}: {stderr}"
        );
    }
    assert!(
        std::fs::read_link(claude.join(".hidden")).is_ok(),
        "names starting with . are not looked at"
    );
}

#[test]
fn copies_that_differ_are_left_until_from_picks_one() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let one = skill(&sandbox.tool_dir(Tool::ClaudeCode).join("pair"), "one\n");
    let two = skill(&sandbox.tool_dir(Tool::Codex).join("pair"), "two\n");

    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);
    assert_eq!(code, 3, "{stderr}");
    assert!(
        stderr.contains("skill pair has 2 copies that differ")
            && stderr.contains("skiman adopt pair --from <path>"),
        "{stderr}"
    );
    assert!(!exists(sandbox.canon().join("skills/pair")));

    let from = two.display().to_string();
    let (code, stdout, stderr) = adopt(&sandbox, &["pair", "--from", &from, "--yes"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(read(sandbox.canon().join("skills/pair/SKILL.md")).ends_with("two\n"));
    let backup = only_backup(&sandbox);
    assert!(read(backup.join("claude-code/pair/SKILL.md")).ends_with("one\n"));
    assert!(read(backup.join("codex/pair/SKILL.md")).ends_with("two\n"));
    assert_eq!(
        std::fs::read_link(&one).unwrap(),
        sandbox.canon().join("skills/pair")
    );
}

/// An app writes its skill over skiman's link with other content (an
/// update): adopt leaves it with both ways on. `--from` the canon's folder
/// keeps the canon's; `--from` the app's copy makes it the own skill, and
/// the canon's old content goes to the backup.
#[test]
fn a_copy_that_differs_from_an_own_skill_is_left_until_from_picks_one() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    sandbox
        .skiman()
        .args(["new", "aside", "-d", "Browse with Aside"])
        .assert()
        .code(0);
    let entry = sandbox.tool_dir(Tool::ClaudeCode).join("aside");
    let canon_skill = sandbox.canon().join("skills/aside");
    let before = tree(&canon_skill);
    let app_writes = || {
        std::fs::remove_file(&entry).unwrap();
        skill(&entry, "Rewritten by the app.\n");
    };
    app_writes();

    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);
    assert_eq!(code, 3, "{stderr}");
    for way in [
        format!("skiman adopt aside --from {}", canon_skill.display()),
        format!("skiman adopt aside --from {}", entry.display()),
    ] {
        assert!(stderr.contains(&way), "{way}\n{stderr}");
    }
    assert_eq!(tree(&canon_skill), before);

    let from = canon_skill.display().to_string();
    let (code, stdout, stderr) = adopt(&sandbox, &["aside", "--from", &from, "--yes"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert_eq!(tree(&canon_skill), before);
    assert_eq!(std::fs::read_link(&entry).unwrap(), canon_skill);

    app_writes();
    let (code, stdout, stderr) = adopt(&sandbox, &["aside", "--from", "claude-code", "--yes"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(read(canon_skill.join("SKILL.md")).ends_with("Rewritten by the app.\n"));
    assert_eq!(std::fs::read_link(&entry).unwrap(), canon_skill);
    let backups = crate::support::backup_dirs(&sandbox);
    let last = backups.last().unwrap();
    assert_eq!(
        tree(last.join("repo/skills/aside")),
        before,
        "the canon's old content"
    );
    assert!(read(last.join("claude-code/aside/SKILL.md")).ends_with("Rewritten by the app.\n"));
}

/// adopt never writes over a third-party skill: its copy is picked by
/// copying the changes in by hand, where they become local modifications.
#[test]
fn from_never_picks_a_copy_over_a_third_party_skill() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let up = sandbox.upstream("acme/pdf");
    up.write("SKILL.md", skill_md("pdf"));
    up.commit("v1");
    sandbox
        .skiman()
        .args(["add", "acme/pdf", "--yes"])
        .assert()
        .code(0);
    let entry = sandbox.tool_dir(Tool::ClaudeCode).join("pdf");
    std::fs::remove_file(&entry).unwrap();
    skill(&entry, "Edited.\n");

    let (code, _, stderr) = adopt(&sandbox, &["pdf", "--from", "claude-code", "--yes"]);

    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("is a third-party skill, and adopt never writes over it"),
        "{stderr}"
    );
    assert!(entry.join("SKILL.md").is_file());
}

/// A copy picked with `--from` that cannot be adopted (it breaks a rule)
/// moves nothing: the other copies stay, so no tool loses the skill.
#[test]
fn a_picked_copy_that_is_left_moves_no_other_copy() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let good = skill(&sandbox.tool_dir(Tool::Codex).join("big"), "");
    let bad = sandbox.tool_dir(Tool::ClaudeCode).join("big");
    write(
        bad.join("SKILL.md"),
        format!("---\nname: big\ndescription: {}\n---\n", "x".repeat(1100)),
    );

    let (code, _, stderr) = adopt(&sandbox, &["big", "--from", "claude-code", "--yes"]);

    assert_eq!(code, 3, "{stderr}");
    assert!(good.join("SKILL.md").is_file(), "{stderr}");
    assert!(
        stderr.contains("it stays while the copy of big picked with --from is left"),
        "{stderr}"
    );
}

/// A skill whose upstream is known is not turned into an own skill, which
/// would lose where it came from: adopt names the commands that track it.
#[test]
fn a_git_clone_and_an_npx_install_are_left_with_the_commands_that_track_them() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let clone = skill(&sandbox.tool_dir(Tool::ClaudeCode).join("cloned"), "");
    sandbox.git(&clone, ["init", "-q"]);
    sandbox.git(
        &clone,
        [
            "remote",
            "add",
            "origin",
            "https://github.com/acme/cloned.git",
        ],
    );
    sandbox.git(&clone, ["add", "-A"]);
    sandbox.git(
        &clone,
        [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "v1",
        ],
    );
    let head = sandbox.git(&clone, ["rev-parse", "HEAD"]);
    skill(&sandbox.tool_dir(Tool::Codex).join("web-design"), "");
    write(
        sandbox.state_home().join("skills/.skill-lock.json"),
        r#"{"version":3,"skills":{"web-design":{"source":"acme/agent-skills","sourceType":"github","sourceUrl":"https://github.com/acme/agent-skills.git","commit":"0123456789abcdef0123456789abcdef01234567","skillPath":"skills/web-design/SKILL.md"}}}"#,
    );

    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 3, "{stderr}");
    let add = format!(
        "skiman add https://github.com/acme/cloned.git --ref {}",
        head.trim()
    );
    assert!(
        stderr.contains("it is a git clone of https://github.com/acme/cloned.git")
            && stderr.contains(&add),
        "{stderr}"
    );
    assert!(
        stderr.contains("`npx skills` installed it from https://github.com/acme/agent-skills.git (skills/web-design)")
            && stderr.contains("skiman add https://github.com/acme/agent-skills/tree/0123456789abcdef0123456789abcdef01234567/skills/web-design --name web-design")
            && stderr.contains("npx skills remove -g web-design"),
        "{stderr}"
    );
    assert!(!exists(sandbox.canon().join("skills/cloned")));

    let (code, stdout, stderr) = adopt(&sandbox, &["cloned", "--copy", "--yes"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(sandbox.canon().join("skills/cloned/SKILL.md").is_file());
    assert!(!exists(sandbox.canon().join("skills/cloned/.git")));
}

/// A third-party skill read from a local folder in a tool directory: its
/// source is never moved to the backup, or `update` could not read it.
#[test]
fn the_local_source_of_a_third_party_skill_is_never_moved() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let source = skill(&sandbox.tool_dir(Tool::Codex).join("pdf"), "");
    // `add` installs it; its source then holds the name in that directory.
    sandbox
        .skiman()
        .arg("add")
        .arg(&source)
        .arg("--yes")
        .assert()
        .code(3);

    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 3, "{stderr}");
    assert!(
        stderr.contains("third-party skill pdf is read from"),
        "{stderr}"
    );
    assert!(source.join("SKILL.md").is_file());
}

#[test]
fn flags_that_need_names_are_usage_errors() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    for (args, said) in [
        (&["--copy", "--yes"][..], "--copy needs the names"),
        (&["--group", "g", "--yes"], "--group needs the names"),
        (
            &["a", "b", "--from", "codex", "--yes"],
            "--from needs exactly one skill name",
        ),
        (
            &["a", "--from", "nowhere", "--yes"],
            "is neither an agent tool id",
        ),
    ] {
        let (code, _, stderr) = adopt(&sandbox, args);
        assert_eq!(code, 2, "{args:?}: {stderr}");
        assert!(stderr.contains(said), "{args:?}: {stderr}");
    }
}

/// Killed at any step, an adopt that copies, registers and moves finishes
/// when run again, ending as a run that was never killed.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn an_adopt_that_copies_registers_and_moves_finishes_when_run_again_after_a_kill() {
    assert_each_kill_finishes(
        |sandbox| {
            init(sandbox);
            ego(sandbox);
            skill(&sandbox.tool_dir(Tool::ClaudeCode).join("notes"), "");
            symlink(
                sandbox.home().join("gone/skill"),
                sandbox.tool_dir(Tool::Codex).join("gone"),
            )
            .unwrap();
            ["adopt", "--yes"].map(String::from).to_vec()
        },
        &[
            "adopt:confirmed",
            "adopt:write:skills/notes",
            "adopt:copied",
            "adopt:write:skiman.toml",
            "adopt:move:codex/gone",
            "adopt:move:claude-code/notes",
        ],
    );
}

/// A tool directory replaced by a link into a linked folder after the plan
/// was made: the entry the plan read is gone from its folder, so nothing
/// is moved, and above all nothing out of the linked folder.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn a_directory_replaced_by_a_link_after_the_plan_moves_nothing_out_of_a_linked_folder() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let company = sandbox.home().join("work/skills");
    let protected = skill(&company.join("notes"), "");
    sandbox
        .skiman()
        .args(["linked", "add", "~/work/skills", "--id", "company"])
        .assert()
        .code(0);
    let claude = sandbox.tool_dir(Tool::ClaudeCode);
    std::fs::remove_file(claude.join("notes")).unwrap();
    skill(&claude.join("notes"), "");
    let swap = format!(
        "mv '{0}' '{0}.aside' && ln -s '{1}' '{0}'",
        claude.display(),
        company.display()
    );

    let output = sandbox
        .skiman()
        .args(["adopt", "--yes"])
        .env("SKIMAN_TEST_HOOK", "adopt:move:claude-code/notes")
        .env("SKIMAN_TEST_HOOK_RUN", &swap)
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("it changed after adopt read it"),
        "{stderr}"
    );
    assert!(
        protected.join("SKILL.md").is_file(),
        "the linked skill stays"
    );
    assert!(
        claude
            .with_extension("aside")
            .join("notes/SKILL.md")
            .is_file()
    );
}

/// A read directory that resolves into the canon is not read: nothing in
/// the canon is a foreign skill or junk.
#[test]
fn a_directory_that_resolves_into_the_canon_is_left() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    // Codex's extra skill directory, made a link into the canon.
    std::fs::create_dir_all(sandbox.canon().join("skills")).unwrap();
    symlink(
        sandbox.canon().join("skills"),
        sandbox.home().join(".codex/skills"),
    )
    .unwrap();
    let gone = sandbox.canon().join("skills/gone");
    symlink(sandbox.home().join("missing"), &gone).unwrap();

    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("it resolves into the canon"), "{stderr}");
    assert!(!stderr.contains("foreign skill"), "{stderr}");
    assert!(
        std::fs::read_link(&gone).is_ok(),
        "the link in the canon stays"
    );
    // Nor does sync tell anyone to adopt what lies in the canon.
    sandbox.skiman().arg("sync").assert().code(0).stderr_eq("");
}

/// On a volume that ignores case, a directory typed in another case than
/// the entry it passes through still passes through it: adopt refuses
/// before it writes, as for the same path typed as on disk.
#[test]
fn a_directory_through_a_moving_entry_typed_in_another_case_refuses_the_run() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let claude = sandbox.tool_dir(Tool::ClaudeCode);
    skill(&claude.join("bbb"), "");
    skill(&claude.join("bbb/extra/child"), "");
    if !claude.join("BBB").exists() {
        return; // a volume that tells case apart: no alias to test
    }
    let codex = sandbox.tool_dir(Tool::Codex);
    std::fs::remove_dir_all(&codex).unwrap();
    symlink(claude.join("BBB/extra"), &codex).unwrap();
    let before = tree(&claude);

    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("lead through an entry adopt would move"),
        "{stderr}"
    );
    assert_eq!(tree(&claude), before);
}

/// A group folder this run makes may not take the name of a skill this run
/// registers: the copy that asked for it is left, the registration goes on.
#[test]
fn a_group_named_like_a_skill_this_run_links_leaves_the_copy() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let foo = skill(&sandbox.home().join("external/foo"), "");
    symlink(&foo, sandbox.tool_dir(Tool::ClaudeCode).join("foo")).unwrap();
    skill(&sandbox.tool_dir(Tool::ClaudeCode).join("bar"), "");

    let (code, _, stderr) = adopt(&sandbox, &["foo", "bar", "--group", "foo", "--yes"]);

    assert_eq!(code, 3, "{stderr}");
    assert!(
        stderr.contains("`foo` cannot be a group: this run registers a linked skill"),
        "{stderr}"
    );
    assert!(manifest(&sandbox).contains("[linked.foo]"));
    assert!(!exists(sandbox.canon().join("skills/foo")));
    // No group took the linked skill's name: sync has no collision to report.
    sandbox.skiman().arg("sync").assert().code(0);
}

/// Picking a copy with `--from` does not drop a known upstream: only
/// `--copy` does, and the command it names installs under the entry's name.
#[test]
fn from_keeps_a_known_upstream_and_copy_drops_it() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let clone = sandbox.tool_dir(Tool::ClaudeCode).join("renamed");
    write(clone.join("SKILL.md"), skill_md("original"));
    sandbox.git(&clone, ["init", "-q"]);
    sandbox.git(
        &clone,
        [
            "remote",
            "add",
            "origin",
            "https://github.com/acme/original.git",
        ],
    );
    sandbox.git(&clone, ["add", "-A"]);
    sandbox.git(
        &clone,
        [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "v1",
        ],
    );

    let (code, _, stderr) = adopt(&sandbox, &["renamed", "--from", "claude-code", "--yes"]);
    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("--name renamed`"), "{stderr}");
    assert!(!exists(sandbox.canon().join("skills/renamed")));

    let (code, stdout, stderr) = adopt(
        &sandbox,
        &["renamed", "--from", "claude-code", "--copy", "--yes"],
    );
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(sandbox.canon().join("skills/renamed/SKILL.md").is_file());
}

/// A folder kept elsewhere that `linked add` accepts is registered even
/// when its content could not be copied into the canon (a link inside):
/// adopt copies none of it.
#[test]
fn a_folder_kept_elsewhere_with_a_link_inside_is_registered() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let notes = skill(&sandbox.home().join("external/notes"), "");
    symlink("SKILL.md", notes.join("alias")).unwrap();
    symlink(&notes, sandbox.tool_dir(Tool::ClaudeCode).join("notes")).unwrap();

    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(manifest(&sandbox).contains("[linked.notes]\npath = \"~/external/notes\"\n"));
}

/// The way on rule D names ends with nothing left: a clone whose upstream
/// keeps a `.gitignore` (which a third-party skill never installs) still
/// counts as a copy of the skill `skiman add` installed.
#[test]
fn the_commands_named_for_a_git_clone_settle_it() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let up = sandbox.upstream("acme/cloned");
    up.write("SKILL.md", skill_md("cloned"))
        .write(".gitignore", "*.log\n")
        .write(".gitattributes", "* text=auto\n");
    let head = up.commit("v1");
    let clone = sandbox.tool_dir(Tool::ClaudeCode).join("cloned");
    sandbox.git(
        sandbox.home(),
        ["clone", "-q", &up.url(), &clone.display().to_string()],
    );

    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);
    assert_eq!(code, 3, "{stderr}");
    let add = format!("skiman add {} --ref {head} --name cloned", up.url());
    assert!(stderr.contains(&add), "{stderr}");

    sandbox
        .skiman()
        .args([
            "add",
            &up.url(),
            "--ref",
            &head,
            "--name",
            "cloned",
            "--yes",
        ])
        .assert()
        .code(3);
    let (code, stdout, stderr) = adopt(&sandbox, &["cloned", "--yes"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(only_backup_with(&sandbox, "claude-code/cloned/.git"));
    sandbox.skiman().arg("sync").assert().code(0).stderr_eq("");
}

/// Whether some backup folder holds `rel`.
fn only_backup_with(sandbox: &Sandbox, rel: &str) -> bool {
    crate::support::backup_dirs(sandbox)
        .iter()
        .any(|dir| exists(dir.join(rel)))
}

/// A link the user names that leads to something other than a skill
/// folder is left with why, like such a folder.
#[test]
fn a_named_link_to_no_skill_folder_is_left() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    std::fs::create_dir_all(sandbox.home().join("plain")).unwrap();
    symlink(
        sandbox.home().join("plain"),
        sandbox.tool_dir(Tool::ClaudeCode).join("plain"),
    )
    .unwrap();

    let (code, _, stderr) = adopt(&sandbox, &["plain", "--yes"]);

    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("it is not a skill folder"), "{stderr}");
}

/// `doctor` names a dangling link in an extra skill directory, as one in a
/// tool directory, and what adopt does with it.
#[test]
fn doctor_names_a_dangling_link_in_an_extra_skill_directory() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let dir = sandbox.home().join(".codex/skills");
    std::fs::create_dir_all(&dir).unwrap();
    symlink(sandbox.home().join("gone"), dir.join("gone")).unwrap();

    let output = sandbox.skiman().arg("doctor").output().unwrap();

    let stdout = String::from_utf8(output.stdout).unwrap();
    let line = format!(
        "dangling link {} -> {}: skiman does not own it; `skiman adopt --dry-run` shows whether adopt moves it to a backup",
        dir.join("gone").display(),
        sandbox.home().join("gone").display()
    );
    assert!(stdout.contains(&line), "{stdout}");
}

/// Whether the sandbox's volume ignores letter case (APFS by default).
fn ignores_case(sandbox: &Sandbox) -> bool {
    let probe = sandbox.root().join("case-probe");
    write(&probe, "");
    sandbox.root().join("CASE-PROBE").exists()
}

/// A third-party skill read from a local folder through a link, its path
/// typed in another case: the link is still its source, and stays.
#[test]
fn a_local_source_typed_in_another_case_is_never_moved() {
    let sandbox = Sandbox::new();
    if !ignores_case(&sandbox) {
        return;
    }
    init(&sandbox);
    let external = skill(&sandbox.home().join("external/bbb"), "");
    let link = sandbox.tool_dir(Tool::ClaudeCode).join("bbb");
    symlink(&external, &link).unwrap();
    let typed = sandbox.tool_dir(Tool::ClaudeCode).join("BBB");
    sandbox
        .skiman()
        .arg("add")
        .arg(&typed)
        .args(["--name", "bbb", "--yes"])
        .output()
        .unwrap();

    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 3, "{stderr}");
    assert!(
        stderr.contains("third-party skill bbb is read from"),
        "{stderr}"
    );
    assert_eq!(std::fs::read_link(&link).unwrap(), external);
}

/// A read directory reached through a link typed in another case: the
/// link still moves, so the directory would lead elsewhere; adopt refuses.
#[test]
fn a_directory_through_a_moving_link_typed_in_another_case_refuses_the_run() {
    let sandbox = Sandbox::new();
    if !ignores_case(&sandbox) {
        return;
    }
    init(&sandbox);
    let outside = skill(&sandbox.home().join("outside/bbb"), "");
    skill(&outside.join("extra/child"), "");
    symlink(&outside, sandbox.tool_dir(Tool::ClaudeCode).join("bbb")).unwrap();
    let codex = sandbox.tool_dir(Tool::Codex);
    std::fs::remove_dir_all(&codex).unwrap();
    symlink(sandbox.tool_dir(Tool::ClaudeCode).join("BBB/extra"), &codex).unwrap();

    let (code, _, stderr) = adopt(&sandbox, &["bbb", "child", "--copy", "--yes"]);

    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("lead through an entry adopt would move"),
        "{stderr}"
    );
    assert!(!exists(sandbox.canon().join("skills/bbb")));
}

/// Two links that type one folder in different cases agree on it.
#[test]
fn links_that_type_one_folder_in_different_cases_register_it_once() {
    let sandbox = Sandbox::new();
    if !ignores_case(&sandbox) {
        return;
    }
    init(&sandbox);
    skill(&sandbox.home().join("External/notes"), "");
    symlink(
        sandbox.home().join("External/notes"),
        sandbox.tool_dir(Tool::ClaudeCode).join("notes"),
    )
    .unwrap();
    symlink(
        sandbox.home().join("external/notes"),
        sandbox.tool_dir(Tool::Codex).join("notes"),
    )
    .unwrap();

    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(manifest(&sandbox).contains("[linked.notes]\npath = \"~/External/notes\"\n"));
}

/// Picking a git clone over an own skill keeps its upstream as on a new
/// name: only `--copy` makes it the own skill's content.
#[test]
fn from_over_an_own_skill_keeps_a_known_upstream() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    sandbox
        .skiman()
        .args(["new", "notes", "-d", "Own notes"])
        .assert()
        .code(0);
    let entry = sandbox.tool_dir(Tool::ClaudeCode).join("notes");
    std::fs::remove_file(&entry).unwrap();
    skill(&entry, "Cloned.\n");
    sandbox.git(&entry, ["init", "-q"]);
    sandbox.git(
        &entry,
        [
            "remote",
            "add",
            "origin",
            "https://github.com/acme/notes.git",
        ],
    );
    sandbox.git(&entry, ["add", "-A"]);
    sandbox.git(
        &entry,
        [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "v1",
        ],
    );

    let (code, _, stderr) = adopt(&sandbox, &["notes", "--from", "claude-code", "--yes"]);
    assert_eq!(code, 3, "{stderr}");
    // Every command it names runs as written.
    let copy = format!("skiman adopt notes --from {} --copy", entry.display());
    assert!(
        stderr.contains("it is a git clone of https://github.com/acme/notes.git")
            && stderr.contains("`skiman remove notes --yes` (the own skill goes to a backup)")
            && stderr.contains(&copy),
        "{stderr}"
    );
    assert!(!read(sandbox.canon().join("skills/notes/SKILL.md")).contains("Cloned."));

    let (code, stdout, stderr) = adopt(
        &sandbox,
        &["notes", "--from", "claude-code", "--copy", "--yes"],
    );
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(read(sandbox.canon().join("skills/notes/SKILL.md")).ends_with("Cloned.\n"));
}

/// Killed at any step, a `--from` that replaces an own skill finishes when
/// the same command runs again: the other copies move before the one kept,
/// so the run that follows still finds it where `--from` names it.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn a_from_run_killed_at_any_step_finishes_when_run_again() {
    assert_each_kill_finishes(
        |sandbox| {
            init(sandbox);
            sandbox
                .skiman()
                .args(["new", "foo", "-d", "Own foo"])
                .assert()
                .code(0);
            for (tool, body) in [(Tool::ClaudeCode, "v2\n"), (Tool::Codex, "v3\n")] {
                let entry = sandbox.tool_dir(tool).join("foo");
                std::fs::remove_file(&entry).unwrap();
                skill(&entry, body);
            }
            ["adopt", "foo", "--from", "claude-code", "--yes"]
                .map(String::from)
                .to_vec()
        },
        &[
            "adopt:write:skills/foo",
            "adopt:copied",
            "adopt:move:codex/foo",
            "adopt:move:claude-code/foo",
        ],
    );
}

/// A directory that cannot be read may hold the named entry: adopt says
/// it cannot read the directory, not that no directory has the entry.
#[test]
fn a_named_adopt_over_a_directory_it_cannot_read_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    init(&sandbox);
    let claude = sandbox.tool_dir(Tool::ClaudeCode);
    skill(&claude.join("foo"), "");
    let chmod = |mode| std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(mode));

    chmod(0o000).unwrap();
    let (code, stdout, stderr) = adopt(&sandbox, &["foo", "--dry-run"]);
    chmod(0o755).unwrap();

    assert_eq!(code, 3, "{stdout}{stderr}");
    let line = format!("{}: cannot read it", "~/.claude/skills");
    assert!(stdout.contains(&line), "{stdout}");
}

/// A folder an extra skill directory is a link to is read through that
/// directory, so it is no folder kept elsewhere: adopt copies it in rather
/// than register a folder its own plan moves away.
#[test]
fn a_folder_inside_an_aliased_extra_directory_is_copied_not_registered() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let external = sandbox.home().join("external");
    skill(&external.join("foo"), "");
    symlink(&external, sandbox.home().join(".codex/skills")).unwrap();
    symlink(
        external.join("foo"),
        sandbox.tool_dir(Tool::ClaudeCode).join("foo"),
    )
    .unwrap();

    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(!manifest(&sandbox).contains("[linked"), "{stdout}");
    assert!(sandbox.canon().join("skills/foo/SKILL.md").is_file());
    for tool in Tool::ALL {
        assert_eq!(
            std::fs::read_link(sandbox.tool_dir(tool).join("foo")).unwrap(),
            sandbox.canon().join("skills/foo")
        );
    }
}

/// A local source whose folder is missing for a while (an unmounted
/// drive) is still a source: the link to it is left, not moved as junk.
#[test]
fn a_local_source_whose_folder_is_missing_for_a_while_is_never_moved() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let external = skill(&sandbox.home().join("external/foo"), "");
    let link = sandbox.tool_dir(Tool::ClaudeCode).join("foo");
    symlink(&external, &link).unwrap();
    sandbox
        .skiman()
        .arg("add")
        .arg(&link)
        .args(["--name", "foo", "--yes"])
        .output()
        .unwrap();
    let away = sandbox.home().join("away");
    std::fs::rename(sandbox.home().join("external"), &away).unwrap();

    let (code, _, stderr) = adopt(&sandbox, &["foo", "--yes"]);
    std::fs::rename(&away, sandbox.home().join("external")).unwrap();

    assert_eq!(code, 3, "{stderr}");
    assert!(
        stderr.contains("third-party skill foo is read from"),
        "{stderr}"
    );
    assert_eq!(std::fs::read_link(&link).unwrap(), external);
}

/// Killed at any step, a `--from` among identical copies, given as a tool
/// or as a path, finishes when the same command runs again.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn a_from_among_identical_copies_killed_at_any_step_finishes_when_run_again() {
    for from in ["claude-code", "<root>/home/.claude/skills/foo"] {
        assert_each_kill_finishes(
            |sandbox| {
                init(sandbox);
                for tool in [Tool::ClaudeCode, Tool::Codex] {
                    skill(&sandbox.tool_dir(tool).join("foo"), "");
                }
                let from = from.replace("<root>", &sandbox.root().display().to_string());
                ["adopt", "foo", "--from", &from, "--yes"]
                    .map(String::from)
                    .to_vec()
            },
            &[
                "adopt:write:skills/foo",
                "adopt:copied",
                "adopt:move:codex/foo",
                "adopt:move:claude-code/foo",
            ],
        );
    }
}

/// Killed after it registered the folder `--from` picked (whose link is
/// then an equivalent link), the same command finishes: the picked link is
/// the skill now, and the other copy goes to the backup.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn a_from_that_registers_a_folder_killed_at_any_step_finishes_when_run_again() {
    assert_each_kill_finishes(
        |sandbox| {
            init(sandbox);
            let external = skill(&sandbox.home().join("external/foo"), "");
            symlink(&external, sandbox.tool_dir(Tool::ClaudeCode).join("foo")).unwrap();
            skill(&sandbox.tool_dir(Tool::Codex).join("foo"), "other\n");
            ["adopt", "foo", "--from", "claude-code", "--yes"]
                .map(String::from)
                .to_vec()
        },
        &["adopt:write:skiman.toml", "adopt:move:codex/foo"],
    );
}

/// Killed at any step, up to the sync after the last move, a `--from`
/// whose picked copy moves before the rest (a link to the other copy, or
/// a copy of the canon's skill) finishes when the same command runs
/// again: the copies left are duplicates of what the canon holds.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn a_from_whose_picked_copy_moved_first_finishes_when_run_again() {
    let link_to_the_other = |sandbox: &Sandbox| {
        skill(&sandbox.tool_dir(Tool::Codex).join("foo"), "");
        symlink(
            sandbox.tool_dir(Tool::Codex).join("foo"),
            sandbox.tool_dir(Tool::ClaudeCode).join("foo"),
        )
        .unwrap();
    };
    let copies_of_the_canon = |sandbox: &Sandbox| {
        sandbox
            .skiman()
            .args(["new", "foo", "-d", "Own foo"])
            .assert()
            .code(0);
        let canon = read(sandbox.canon().join("skills/foo/SKILL.md"));
        for tool in [Tool::ClaudeCode, Tool::Codex] {
            let entry = sandbox.tool_dir(tool).join("foo");
            std::fs::remove_file(&entry).unwrap();
            write(entry.join("SKILL.md"), &canon);
        }
    };
    let cases: [&dyn Fn(&Sandbox); 2] = [&link_to_the_other, &copies_of_the_canon];
    for arrange in cases {
        assert_each_kill_finishes(
            |sandbox| {
                init(sandbox);
                arrange(sandbox);
                let from = sandbox.tool_dir(Tool::ClaudeCode).join("foo");
                [
                    "adopt",
                    "foo",
                    "--from",
                    &from.display().to_string(),
                    "--yes",
                ]
                .map(String::from)
                .to_vec()
            },
            &[
                "adopt:move:codex/foo",
                "adopt:move:claude-code/foo",
                "adopt:moved",
            ],
        );
    }
}

/// A `--from` whose picked copy is gone never moves a copy that differs
/// from the canon's skill: that would be a choice nobody made.
#[test]
fn a_from_whose_copy_is_gone_moves_no_copy_that_differs() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    sandbox
        .skiman()
        .args(["new", "foo", "-d", "Own foo"])
        .assert()
        .code(0);
    let codex = sandbox.tool_dir(Tool::Codex).join("foo");
    std::fs::remove_file(&codex).unwrap();
    skill(&codex, "Differs.\n");
    let gone = sandbox.home().join(".claude/skills/gone-copy/foo");

    let (code, _, stderr) = adopt(
        &sandbox,
        &["foo", "--from", &gone.display().to_string(), "--yes"],
    );

    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("is no copy of skill foo"), "{stderr}");
    assert!(codex.join("SKILL.md").is_file());
    // A path that is there but is no copy is refused even when every copy
    // left is a duplicate: `--from` names no copy adopt could keep.
    std::fs::remove_dir_all(&codex).unwrap();
    let canon = read(sandbox.canon().join("skills/foo/SKILL.md"));
    write(codex.join("SKILL.md"), &canon);
    let elsewhere = skill(&sandbox.home().join("Downloads/foo"), "Newer.\n");
    let (code, _, stderr) = adopt(
        &sandbox,
        &["foo", "--from", &elsewhere.display().to_string(), "--yes"],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("is no copy of skill foo"), "{stderr}");
}

/// A folder that holds a directory adopt reads is no folder kept
/// elsewhere either: registered, adopt could never move an entry out of
/// that directory again. Its linked skills are registered one by one.
#[test]
fn a_folder_that_holds_a_read_directory_is_not_registered() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let ext = sandbox.home().join("ext");
    for name in ["a", "b", "codex-skills/c1"] {
        skill(&ext.join(name), "");
    }
    symlink(
        ext.join("codex-skills"),
        sandbox.home().join(".codex/skills"),
    )
    .unwrap();
    for name in ["a", "b"] {
        symlink(
            ext.join(name),
            sandbox.tool_dir(Tool::ClaudeCode).join(name),
        )
        .unwrap();
    }

    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 0, "{stdout}{stderr}");
    let manifest = manifest(&sandbox);
    assert!(!manifest.contains("[linked.ext]"), "{manifest}");
    assert!(
        manifest.contains("[linked.a]") && manifest.contains("[linked.b]"),
        "{manifest}"
    );
    assert!(sandbox.canon().join("skills/c1/SKILL.md").is_file());
    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (0, "nothing to adopt\n", "")
    );
}

/// A read directory that only overlaps a linked folder is not told to go:
/// skiman does not distribute every skill it holds.
#[test]
fn a_read_directory_that_overlaps_a_linked_folder_is_told_how_to_settle_it() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let stuff = sandbox.home().join("stuff");
    for name in ["x", "y"] {
        skill(&stuff.join(name), "");
    }
    symlink(&stuff, sandbox.home().join(".codex/skills")).unwrap();
    sandbox
        .skiman()
        .args(["linked", "add", "~/stuff/x"])
        .assert()
        .code(0);

    let (code, stdout, _) = adopt(&sandbox, &["--dry-run"]);

    assert_eq!(code, 3, "{stdout}");
    assert!(
        stdout.contains("point this directory elsewhere, or move the linked folder")
            && !stdout.contains("remove this link"),
        "{stdout}"
    );
}

/// Killed at any step, a `--from` that picks a copy of the canon's skill
/// over a copy that differs finishes when the same command runs again:
/// the differing copy moves while the picked one is still in place.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn a_from_that_keeps_the_canon_over_a_differing_copy_finishes_after_a_kill() {
    for from in ["claude-code", "<root>/home/.claude/skills/foo"] {
        assert_each_kill_finishes(
            |sandbox| {
                init(sandbox);
                sandbox
                    .skiman()
                    .args(["new", "foo", "-d", "Own foo"])
                    .assert()
                    .code(0);
                let canon = read(sandbox.canon().join("skills/foo/SKILL.md"));
                for (tool, extra) in [(Tool::ClaudeCode, ""), (Tool::Codex, "V2 extra\n")] {
                    let entry = sandbox.tool_dir(tool).join("foo");
                    std::fs::remove_file(&entry).unwrap();
                    write(entry.join("SKILL.md"), format!("{canon}{extra}"));
                }
                let from = from.replace("<root>", &sandbox.root().display().to_string());
                ["adopt", "foo", "--from", &from, "--yes"]
                    .map(String::from)
                    .to_vec()
            },
            &[
                "adopt:move:codex/foo",
                "adopt:move:claude-code/foo",
                "adopt:moved",
            ],
        );
    }
}

/// A copy picked with `--from` that leads into a copy of the same name it
/// did not pick must move first, so a run stopped between the two could
/// not be finished by the same command: adopt leaves the skill and writes
/// nothing for it.
#[test]
fn a_picked_copy_inside_a_copy_not_picked_is_left_and_nothing_is_written() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let outer = skill(&sandbox.tool_dir(Tool::Codex).join("foo"), "Outer.\n");
    let inner = outer.join("sub");
    write(
        inner.join("SKILL.md"),
        format!("{}Inner.\n", skill_md("foo")),
    );
    let picked = sandbox.tool_dir(Tool::ClaudeCode).join("foo");
    symlink(&inner, &picked).unwrap();
    let before = tree(&outer);

    for from in [picked.display().to_string(), "claude-code".to_owned()] {
        let (code, _, stderr) = adopt(&sandbox, &["foo", "--from", &from, "--yes"]);
        assert_eq!(code, 3, "{stderr}");
        assert!(
            stderr.contains("move one of the two by hand, or pick the other"),
            "{stderr}"
        );
        assert!(!exists(sandbox.canon().join("skills/foo")));
        assert_eq!(tree(&outer), before);
        assert_eq!(std::fs::read_link(&picked).unwrap(), inner);
    }
}

/// `--from` the canon's own folder, as adopt advises for a copy that
/// differs, is carried out even when a duplicate inside that copy has to
/// move first: only the copy `--from` names has to move last.
#[test]
fn from_the_canon_with_a_duplicate_inside_a_differing_copy_is_carried_out() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    sandbox
        .skiman()
        .args(["new", "foo", "-d", "Own foo"])
        .assert()
        .code(0);
    let canon = read(sandbox.canon().join("skills/foo/SKILL.md"));
    let outer = sandbox.tool_dir(Tool::Codex).join("foo");
    std::fs::remove_file(&outer).unwrap();
    write(outer.join("SKILL.md"), format!("{canon}V2\n"));
    write(outer.join("sub/SKILL.md"), &canon);
    let claude = sandbox.tool_dir(Tool::ClaudeCode).join("foo");
    std::fs::remove_file(&claude).unwrap();
    symlink(outer.join("sub"), &claude).unwrap();

    let from = sandbox.canon().join("skills/foo").display().to_string();
    let (code, stdout, stderr) = adopt(&sandbox, &["foo", "--from", &from, "--yes"]);

    assert_eq!(code, 0, "{stdout}{stderr}");
    for tool in [Tool::ClaudeCode, Tool::Codex] {
        assert_eq!(
            std::fs::read_link(sandbox.tool_dir(tool).join("foo")).unwrap(),
            sandbox.canon().join("skills/foo")
        );
    }
}

/// A `--from` path that is there but is no copy is refused when no
/// foreign copy is left too: adopt says it took nothing from it.
#[test]
fn a_from_path_that_is_no_copy_is_refused_when_nothing_is_left() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    sandbox
        .skiman()
        .args(["new", "foo", "-d", "Own foo"])
        .assert()
        .code(0);
    let elsewhere = skill(&sandbox.home().join("Downloads/foo"), "Newer.\n");

    let (code, _, stderr) = adopt(
        &sandbox,
        &["foo", "--from", &elsewhere.display().to_string(), "--yes"],
    );

    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("is no copy of skill foo"), "{stderr}");
}

/// `--from` an entry adopt leaves anyway keeps that entry's own reason.
#[test]
fn from_an_entry_adopt_leaves_keeps_its_reason() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let entry = sandbox.tool_dir(Tool::ClaudeCode).join("Foo_Bar");
    write(entry.join("SKILL.md"), skill_md("foo-bar"));

    let (code, _, stderr) = adopt(
        &sandbox,
        &["Foo_Bar", "--from", &entry.display().to_string(), "--yes"],
    );

    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("is not a valid skill name"), "{stderr}");
}

/// A `.gitignore` that cannot take `/linked/` refuses the run before
/// anything is written: exit 1 means nothing changed.
#[test]
fn a_gitignore_that_is_a_link_refuses_the_run_before_any_write() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let gitignore = sandbox.canon().join(".gitignore");
    let real = sandbox.root().join("gitignore-real");
    std::fs::rename(&gitignore, &real).unwrap();
    symlink(&real, &gitignore).unwrap();
    skill(&sandbox.tool_dir(Tool::ClaudeCode).join("plain"), "");
    let kept = skill(&sandbox.home().join("apps/kept"), "");
    symlink(&kept, sandbox.tool_dir(Tool::ClaudeCode).join("kept")).unwrap();

    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 1, "{stdout}{stderr}");
    assert!(
        stderr.contains("is a link, so skiman cannot add `/linked/`"),
        "{stderr}"
    );
    assert!(!exists(sandbox.canon().join("skills/plain")));
    assert!(!manifest(&sandbox).contains("[linked"));
}

/// A folder kept elsewhere whose content could not be copied (a link
/// inside) is registered by `--from` its link, and the same command run
/// again, or after a kill at any step, finishes with nothing to do.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn a_from_that_registers_a_folder_with_a_link_inside_finishes_when_run_again() {
    let setup = |sandbox: &Sandbox| {
        init(sandbox);
        let kept = skill(&sandbox.home().join("apps/kept"), "");
        write(sandbox.home().join("apps/data"), "data\n");
        symlink("../data", kept.join("data")).unwrap();
        let link = sandbox.tool_dir(Tool::ClaudeCode).join("kept");
        symlink(&kept, &link).unwrap();
        [
            "adopt",
            "kept",
            "--from",
            &link.display().to_string(),
            "--yes",
        ]
        .map(String::from)
        .to_vec()
    };
    let sandbox = Sandbox::new();
    let args = setup(&sandbox);
    sandbox.skiman().args(&args).assert().code(0);
    sandbox
        .skiman()
        .args(&args)
        .assert()
        .code(0)
        .stdout_eq("nothing to adopt\n");
    assert_each_kill_finishes(setup, &["adopt:write:skiman.toml", "adopt:moved"]);
}

/// The entry `--from` names through a link to its directory is the same
/// entry: adopt leaves it with its own reason.
#[test]
fn from_an_entry_named_through_a_link_keeps_its_reason() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    write(
        sandbox.tool_dir(Tool::ClaudeCode).join("Foo_Bar/SKILL.md"),
        skill_md("foo-bar"),
    );
    let alias = sandbox.home().join("cs");
    symlink(sandbox.tool_dir(Tool::ClaudeCode), &alias).unwrap();

    let from = alias.join("Foo_Bar").display().to_string();
    let (code, _, stderr) = adopt(&sandbox, &["Foo_Bar", "--from", &from, "--yes"]);

    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("is not a valid skill name"), "{stderr}");
}

/// A `skiman.toml` that breaks a rule takes no new table: the registration
/// is left with the rule's line, and the own skills still go in.
#[test]
fn a_skiman_toml_that_breaks_a_rule_leaves_the_registrations_only() {
    let sandbox = Sandbox::new();
    init(&sandbox);
    let file = sandbox.canon().join("skiman.toml");
    write(&file, format!("{}\n[bogus]\nkey = 1\n", read(&file)));
    skill(&sandbox.tool_dir(Tool::ClaudeCode).join("plain"), "");
    let kept = skill(&sandbox.home().join("apps/kept"), "");
    symlink(&kept, sandbox.tool_dir(Tool::ClaudeCode).join("kept")).unwrap();

    let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

    assert_eq!(code, 3, "{stdout}{stderr}");
    assert!(
        stderr.contains("is not registered: refusing to write content that breaks the rules"),
        "{stderr}"
    );
    assert!(sandbox.canon().join("skills/plain/SKILL.md").is_file());
    assert!(!manifest(&sandbox).contains("[linked"));
}

/// A linked folder adopt cannot read as a copy (a link inside) is still
/// the skill `--from` keeps: a copy that arrives later, or one a killed run
/// left, goes to the backup on the same command, and `--from` the folder
/// itself has nothing to do.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the test hook, which only debug builds have"
)]
fn from_a_linked_folder_adopt_cannot_read_as_a_copy_settles_every_other_copy() {
    let setup = |sandbox: &Sandbox| {
        init(sandbox);
        let kept = skill(&sandbox.home().join("apps/kept"), "");
        write(sandbox.home().join("apps/data"), "data\n");
        symlink("../data", kept.join("data")).unwrap();
        let link = sandbox.tool_dir(Tool::ClaudeCode).join("kept");
        symlink(&kept, &link).unwrap();
        skill(&sandbox.home().join(".codex/skills/kept"), "Other.\n");
        [
            "adopt",
            "kept",
            "--from",
            &link.display().to_string(),
            "--yes",
        ]
        .map(String::from)
        .to_vec()
    };
    assert_each_kill_finishes(
        setup,
        &[
            "adopt:write:skiman.toml",
            "adopt:move:codex/.codex/skills/kept",
            "adopt:moved",
        ],
    );

    let sandbox = Sandbox::new();
    let args = setup(&sandbox);
    sandbox.skiman().args(&args).assert().code(0);
    // A copy that arrives after the registration: left without `--from`,
    // since adopt cannot compare it, and moved with it.
    let late = skill(&sandbox.home().join(".codex/skills/kept"), "Late.\n");
    let (code, _, stderr) = adopt(&sandbox, &["--yes"]);
    assert_eq!(code, 3, "{stderr}");
    assert!(
        stderr.contains("adopt cannot tell whether it differs from the linked skill kept"),
        "{stderr}"
    );
    sandbox.skiman().args(&args).assert().code(0);
    assert!(!exists(&late));
    let folder = sandbox.home().join("apps/kept").display().to_string();
    let (code, stdout, stderr) = adopt(&sandbox, &["kept", "--from", &folder, "--yes"]);
    assert_eq!(
        (code, stdout.as_str()),
        (0, "nothing to adopt\n"),
        "{stderr}"
    );
}

/// The rules' warnings on what adopt writes come once, whether the run
/// only copies or also registers a linked folder.
#[test]
fn adopt_prints_each_rule_warning_on_what_it_writes_once() {
    let body = format!("{}\n", "x".repeat(24100));
    let warning = "skill-body-size";
    for registers in [false, true] {
        let sandbox = Sandbox::new();
        init(&sandbox);
        skill(&sandbox.tool_dir(Tool::ClaudeCode).join("big"), &body);
        if registers {
            let kept = skill(&sandbox.home().join("apps/kept"), "");
            symlink(&kept, sandbox.tool_dir(Tool::ClaudeCode).join("kept")).unwrap();
        }

        let (code, stdout, stderr) = adopt(&sandbox, &["--yes"]);

        assert_eq!(code, 0, "{stdout}{stderr}");
        assert_eq!(
            stderr.matches(warning).count(),
            1,
            "registers {registers}: {stderr}"
        );
    }
}
