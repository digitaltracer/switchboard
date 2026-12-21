//! Which folder a session works in: a checkout that already exists, or a new git worktree and
//! where it goes.

use std::path::{Path, PathBuf};

use crate::proto::{RepoPlaces, SpaceFolder, WorktreeLocation};

/// Longest worktree name; it is also the branch.
pub const MAX_NAME: usize = 60;

/// Lowercase letters, digits, `-`, `_` and `.`, starting and ending with a letter or digit, so it
/// is safe as a branch, a folder and an argument.
pub fn check_name(name: &str) -> Result<(), String> {
    let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let ok = name.len() <= MAX_NAME
        && name.starts_with(word)
        && name.ends_with(word)
        && name
            .chars()
            .all(|c| word(c) || matches!(c, '-' | '_' | '.'))
        && !name.contains("..")
        && !name.ends_with(".lock");
    ok.then_some(()).ok_or_else(|| {
        format!("a worktree's name is up to {MAX_NAME} lowercase letters, digits, - and _")
    })
}

/// The folder new worktrees go in as the owner typed it: absolute or from `~/`, with no `..`.
pub fn check_folder(path: &str) -> Result<(), String> {
    let rest = path.strip_prefix("~/").or_else(|| path.strip_prefix('/'));
    let ok = path.len() <= 400
        && !path.chars().any(char::is_control)
        && rest.is_some_and(|r| !r.trim().is_empty() && !r.split('/').any(|part| part == ".."));
    ok.then_some(())
        .ok_or_else(|| "the folder must be a full path, starting with / or ~/".into())
}

pub fn tilde(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

pub fn expand(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if path == "~" => home.to_owned(),
        None => path.into(),
    }
}

/// The git checkout `dir` is in. A home folder kept in git isn't one: everything is inside it.
pub fn checkout(dir: &Path, home: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .take_while(|d| !home.starts_with(d))
        .find(|d| d.join(".git").exists())
        .map(Path::to_owned)
}

/// The git folder a checkout and all its linked worktrees share.
fn common_dir(checkout: &Path) -> Option<PathBuf> {
    let dot = checkout.join(".git");
    if dot.is_dir() {
        return dot.canonicalize().ok();
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let git = checkout.join(text.strip_prefix("gitdir:")?.trim());
    let common = match std::fs::read_to_string(git.join("commondir")) {
        Ok(rel) => git.join(rel.trim()),
        Err(_) => git,
    };
    common.canonicalize().ok()
}

/// Whether `folder` is in a checkout of the repo `repo` is in.
pub fn same_repo(folder: &Path, repo: &Path, home: &Path) -> bool {
    let common = |p: &Path| checkout(p, home).and_then(|c| common_dir(&c));
    common(folder).is_some_and(|f| common(repo) == Some(f))
}

/// A folder a space's terminal is in, and which of `repos` it belongs to; none once deleted.
pub fn space_folder(cwd: &Path, repos: &[String], home: &Path) -> Option<SpaceFolder> {
    if !cwd.is_dir() {
        return None;
    }
    let top = checkout(cwd, home).unwrap_or_else(|| cwd.to_owned());
    Some(SpaceFolder {
        repo: repos
            .iter()
            .find(|r| same_repo(&top, Path::new(r), home))
            .cloned(),
        path: tilde(&top, home),
    })
}

/// A new worktree's path is this followed by its name.
pub fn worktree_prefix(
    repo: &Path,
    location: &WorktreeLocation,
    home: &Path,
) -> Result<String, String> {
    let top = checkout(repo, home).ok_or("the project's folder isn't a git repository")?;
    let name = top
        .file_name()
        .ok_or("the project's folder has no name")?
        .to_string_lossy()
        .into_owned();
    let within = |dir: PathBuf| {
        format!(
            "{}/{name}-",
            dir.display().to_string().trim_end_matches('/')
        )
    };
    match location {
        WorktreeLocation::Sibling => {
            // A repo nested in another goes beside the outer one, not inside its checkout.
            let mut dir = top.parent().unwrap_or(&top).to_owned();
            while let Some(outer) = checkout(&dir, home) {
                dir = outer.parent().unwrap_or(&outer).to_owned();
            }
            Ok(within(dir))
        }
        WorktreeLocation::Herdr => Ok(format!(
            "{}/{name}/",
            home.join(".herdr/worktrees").display()
        )),
        WorktreeLocation::Folder { path } => {
            check_folder(path)?;
            let dir = expand(path, home);
            match checkout(&dir, home) {
                Some(c) => Err(format!(
                    "{path} is inside the git repository {}; choose another folder for worktrees in Settings",
                    tilde(&c, home)
                )),
                None => Ok(within(dir)),
            }
        }
    }
}

pub fn repo_places(repo: &str, location: &WorktreeLocation, home: &Path) -> RepoPlaces {
    let path = Path::new(repo);
    let prefix = worktree_prefix(path, location, home);
    RepoPlaces {
        repo: repo.to_owned(),
        folder: tilde(path, home),
        problem: prefix.as_ref().err().cloned(),
        worktree_prefix: prefix.ok().map(|p| {
            let home = format!("{}/", home.display());
            match p.strip_prefix(&home) {
                Some(rest) => format!("~/{rest}"),
                None => p,
            }
        }),
    }
}

#[cfg(test)]
#[path = "places_tests.rs"]
mod tests;
