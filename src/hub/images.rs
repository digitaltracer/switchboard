//! Pictures from agents' conversations. They go to paired phones only, through the app API, and
//! only once the owner has turned them on: a picture can't be masked. The hub passes one on and
//! keeps nothing of it. The other way, a picture the owner sends goes to the runner's own folder
//! on the agent's machine, and a prompt then names it.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};

use super::*;
use crate::proto::{CAP_IMAGES, CAP_UPLOADS, ImageData};
use crate::runner::uploads::MAX_PER_MESSAGE;

const SETTINGS_KEY: &str = "images";

/// A picture as the phone gets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub media_type: String,
    /// Padded base64.
    pub data: String,
}

impl SessionService {
    /// Whether paired phones may show pictures. Off until the owner turns it on.
    pub async fn images_on(&self) -> Result<bool, HubError> {
        Ok(self.store.setting(SETTINGS_KEY).await?.as_deref() == Some("on"))
    }

    pub async fn set_images_on(&self, caller: &Caller, on: bool) -> Result<(), HubError> {
        self.store
            .set_setting(SETTINGS_KEY, if on { "on" } else { "off" })
            .await?;
        self.audit(&caller.actor, None, "images_set", json!({ "on": on }))
            .await
    }

    pub async fn session_image(
        &self,
        caller: &Caller,
        session_id: &str,
        id: &str,
    ) -> Result<Image, HubError> {
        self.may_show(caller).await?;
        let s = self.live_session(session_id).await?;
        let agent = s
            .agent_name
            .ok_or_else(|| HubError::BadRequest("this session has no agent name".into()))?;
        self.image_of(&s.machine_id, &agent, id).await
    }

    /// As `session_image`, for an agent Switchboard didn't start.
    pub async fn agent_image(
        &self,
        caller: &Caller,
        machine: &str,
        agent: &str,
        id: &str,
    ) -> Result<Image, HubError> {
        self.may_show(caller).await?;
        self.known_machine(machine)?;
        self.image_of(machine, agent, id).await
    }

    async fn may_show(&self, caller: &Caller) -> Result<(), HubError> {
        match caller.door == Door::App && self.images_on().await? {
            true => Ok(()),
            false => Err(HubError::ImagesOff),
        }
    }

    async fn image_of(&self, machine: &str, agent: &str, id: &str) -> Result<Image, HubError> {
        if !self.runners.can(machine, CAP_IMAGES) {
            return Err(HubError::RunnerTooOld(machine.into()));
        }
        let op = Op::Image {
            agent: agent.to_owned(),
            id: id.to_owned(),
        };
        let v = self
            .runners
            .call(machine, op, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(machine, e))?;
        let bad = |e: String| HubError::BadRequest(format!("runner image: {e}"));
        let got: ImageData = serde_json::from_value(v).map_err(|e| bad(e.to_string()))?;
        let bytes = STANDARD_NO_PAD
            .decode(got.data.replace(',', ""))
            .map_err(|e| bad(e.to_string()))?;
        Ok(Image {
            media_type: got.media_type,
            data: STANDARD.encode(bytes),
        })
    }

    /// Keeps a picture on `machine` for a prompt to carry, and returns its name there. The same
    /// picture gets the same name, so a retry is safe.
    pub async fn put_image(
        &self,
        caller: &Caller,
        machine: &str,
        data: String,
    ) -> Result<String, HubError> {
        if caller.door != Door::App {
            return Err(HubError::BadRequest(
                "only a paired phone can send pictures".into(),
            ));
        }
        self.known_machine(machine)?;
        self.can_take(machine, &[String::new()])?;
        let bytes = data.len() * 3 / 4;
        let v = self
            .runners
            .call(machine, Op::PutImage { data }, CALL_TIMEOUT)
            .await
            .map_err(|e| runner_error(machine, e))?;
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| HubError::BadRequest("runner image: no name".into()))?
            .to_owned();
        self.audit(
            &caller.actor,
            None,
            "image_put",
            json!({ "machine_id": machine, "name": name, "bytes": bytes }),
        )
        .await?;
        Ok(name)
    }

    /// Whether a prompt on `machine` may carry `images`.
    pub(super) fn can_take(&self, machine: &str, images: &[String]) -> Result<(), HubError> {
        if images.len() > MAX_PER_MESSAGE {
            return Err(HubError::BadRequest(format!(
                "a message takes up to {MAX_PER_MESSAGE} pictures"
            )));
        }
        if !images.is_empty() && !self.runners.can(machine, CAP_UPLOADS) {
            return Err(HubError::RunnerTooOld(machine.into()));
        }
        Ok(())
    }
}
