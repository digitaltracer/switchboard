//! Where sessions work: the owner's worktree setting, each project's folders on a machine, and
//! the Herdr app's spaces with the folders open in them.

use super::*;
use crate::proto::{RepoPlaces, SpaceInfo, WorktreeLocation};

const SETTINGS_KEY: &str = "worktrees";
const PLACES_TIMEOUT: Duration = Duration::from_secs(5);

/// A project's folder on one machine, and where a new worktree of it would go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPlaces {
    pub project_id: String,
    pub places: RepoPlaces,
}

/// A Herdr app space, whether or not an agent runs in it. Its text is masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Space {
    pub machine_id: String,
    pub space_id: String,
    pub name: String,
    pub folders: Vec<OpenFolder>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFolder {
    pub path: String,
    /// The project it is a checkout of; none when it's in no project, so nothing starts there.
    pub project_id: Option<String>,
}

impl SessionService {
    /// Where new worktrees go, on every machine.
    pub async fn worktree_location(&self) -> Result<WorktreeLocation, HubError> {
        Ok(self
            .store
            .setting(SETTINGS_KEY)
            .await?
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default())
    }

    pub async fn set_worktree_location(
        &self,
        caller: &Caller,
        location: WorktreeLocation,
    ) -> Result<(), HubError> {
        if let WorktreeLocation::Folder { path } = &location {
            crate::runner::places::check_folder(path).map_err(HubError::BadRequest)?;
        }
        let v = serde_json::to_value(&location).expect("serializes");
        self.store.set_setting(SETTINGS_KEY, &v.to_string()).await?;
        self.audit(&caller.actor, None, "worktree_location_set", v)
            .await
    }

    /// Each project's repo on `machine`, with its project.
    fn repos_on(&self, machine: &str) -> Vec<(String, String)> {
        self.cfg
            .projects
            .iter()
            .filter_map(|p| Some((p.repos.get(machine)?, p)))
            .map(|(repo, p)| (repo.to_string_lossy().into_owned(), p.id.clone()))
            .collect()
    }

    /// None from a runner too old to choose the folder.
    pub async fn project_places(
        &self,
        machine: &str,
    ) -> Result<Option<Vec<ProjectPlaces>>, HubError> {
        if !self.runners.can(machine, CAP_PLACE) {
            return Ok(None);
        }
        let repos = self.repos_on(machine);
        let op = Op::Places {
            repos: repos.iter().map(|(r, _)| r.clone()).collect(),
            location: self.worktree_location().await?,
        };
        let v = self
            .runners
            .call(machine, op, PLACES_TIMEOUT)
            .await
            .map_err(HubError::Runner)?;
        let places: Vec<RepoPlaces> = serde_json::from_value(v)
            .map_err(|e| HubError::Runner(ProtoError::new(ErrorCode::Internal, e.to_string())))?;
        let places = places
            .into_iter()
            .zip(repos)
            .map(|(p, (_, project_id))| ProjectPlaces {
                project_id,
                places: RepoPlaces {
                    folder: redact_str(&p.folder),
                    worktree_prefix: p.worktree_prefix.as_deref().map(redact_str),
                    problem: p.problem.as_deref().map(redact_str),
                    ..p
                },
            })
            .collect();
        Ok(Some(places))
    }

    /// The Herdr app's spaces on every connected machine that can list them. One that doesn't
    /// answer is left out, and its spaces show through their agents only.
    pub async fn spaces(&self) -> Vec<Space> {
        let asks = self
            .machines()
            .into_iter()
            .filter(|m| m.connected && self.runners.can(&m.id, CAP_PLACE))
            .map(|m| async move {
                let found = self.spaces_on(&m.id).await;
                found.unwrap_or_else(|e| {
                    tracing::warn!(machine = %m.id, error = %e, "listing spaces");
                    Vec::new()
                })
            });
        futures_util::future::join_all(asks).await.concat()
    }

    async fn spaces_on(&self, machine: &str) -> Result<Vec<Space>, ProtoError> {
        let repos = self.repos_on(machine);
        let op = Op::Spaces {
            repos: repos.iter().map(|(r, _)| r.clone()).collect(),
        };
        let v = self.runners.call(machine, op, PLACES_TIMEOUT).await?;
        let spaces: Vec<SpaceInfo> = serde_json::from_value(v)
            .map_err(|e| ProtoError::new(ErrorCode::Internal, e.to_string()))?;
        let project = |repo: Option<String>| {
            let repo = repo?;
            let (_, id) = repos.iter().find(|(r, _)| *r == repo)?;
            Some(id.clone())
        };
        Ok(spaces
            .into_iter()
            .map(|s| Space {
                machine_id: machine.to_owned(),
                space_id: s.space_id,
                name: redact_str(&s.name),
                folders: s
                    .folders
                    .into_iter()
                    .map(|f| OpenFolder {
                        path: redact_str(&f.path),
                        project_id: project(f.repo),
                    })
                    .collect(),
            })
            .collect())
    }
}
