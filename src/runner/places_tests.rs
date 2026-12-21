use super::*;
use WorktreeLocation::{Folder, Herdr, Sibling};

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["commit", "-qm", "init", "--allow-empty"]);
}

fn home() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    (dir, home)
}

#[test]
fn names_are_safe_as_a_branch_a_folder_and_an_argument() {
    for good in ["fix-retry", "a", "v1.2_x", "9lives"] {
        assert!(check_name(good).is_ok(), "{good}");
    }
    let long = "x".repeat(MAX_NAME + 1);
    for bad in [
        "", "-f", "fix-", "a/b", "../x", "a..b", "A", "a b", "x.lock", "é", &long,
    ] {
        assert!(check_name(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_typed_folder_is_a_full_path() {
    for good in ["~/worktrees", "/srv/wt", "~/a b"] {
        assert!(check_folder(good).is_ok(), "{good}");
    }
    for bad in [
        "", "wt", "~", "/", "~/", "~/../x", "/a/../b", "~bob/x", "/a\nb",
    ] {
        assert!(check_folder(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_worktree_goes_where_the_setting_says() {
    let (_dir, home) = home();
    let r = home.join("work/inbound-se");
    repo(&r);
    let prefix = |l: &WorktreeLocation| repo_places(&r.to_string_lossy(), l, &home);
    let at = |l| prefix(&l).worktree_prefix.unwrap();
    assert_eq!(at(Sibling), "~/work/inbound-se-");
    assert_eq!(at(Herdr), "~/.herdr/worktrees/inbound-se/");
    let folder = |p: &str| Folder { path: p.into() };
    assert_eq!(at(folder("~/wt/")), "~/wt/inbound-se-");
    assert_eq!(prefix(&Sibling).folder, "~/work/inbound-se");
    let inside = prefix(&folder("~/work/inbound-se/wt"));
    assert_eq!(inside.worktree_prefix, None);
    assert!(
        inside
            .problem
            .unwrap()
            .contains("inside the git repository")
    );
}

#[test]
fn a_nested_repos_worktree_goes_beside_the_outer_repo() {
    let (_dir, home) = home();
    repo(&home.join("work/outer"));
    let inner = home.join("work/outer/demo");
    repo(&inner);
    let p = worktree_prefix(&inner, &Sibling, &home).unwrap();
    assert_eq!(p, home.join("work/demo-").to_string_lossy());
}

#[test]
fn a_home_folder_kept_in_git_holds_nothing_back() {
    let (_dir, home) = home();
    repo(&home);
    let r = home.join("work/app");
    repo(&r);
    let p = worktree_prefix(&r, &Sibling, &home).unwrap();
    assert_eq!(p, home.join("work/app-").to_string_lossy());
    assert_eq!(checkout(&home.join("work"), &home), None);
}

#[test]
fn a_spaces_folder_is_its_checkout_and_knows_its_repo() {
    let (_dir, home) = home();
    let (app, other) = (home.join("app"), home.join("other"));
    repo(&app);
    repo(&other);
    let linked = home.join("app-fix");
    git(
        &app,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "fix",
            &linked.to_string_lossy(),
        ],
    );
    std::fs::create_dir_all(linked.join("src/deep")).unwrap();
    std::fs::create_dir_all(home.join("notes")).unwrap();
    let repos = [app.to_string_lossy().into_owned()];
    let of = |p: &str| space_folder(&home.join(p), &repos, &home).map(|f| (f.path, f.repo));
    let mine = Some(repos[0].clone());
    assert_eq!(of("app"), Some(("~/app".into(), mine.clone())));
    assert_eq!(of("app-fix/src/deep"), Some(("~/app-fix".into(), mine)));
    assert_eq!(of("other"), Some(("~/other".into(), None)));
    assert_eq!(of("notes"), Some(("~/notes".into(), None)));
    assert_eq!(of("gone"), None);
}
