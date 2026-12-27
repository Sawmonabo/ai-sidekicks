//! Chromium creates real, structured-cloneable handles for the selected staging entries.
//! Only the execution context that opened the picker can accept this private drag.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::preview::screencast::PreviewFileChooserMode;
use sidekicks_contracts::wire::id::mint_uuid_v7;

use super::{Context, Request};
use crate::cdp::{Connection, Result};
use crate::input_owner::Owner;
use crate::pages::Refusal;
use crate::screencast::DeviceInput;

impl Context {
    pub(super) async fn pick(
        &self,
        connection: &Connection,
        owner: &Arc<Owner>,
        device: &DeviceInput,
        id: &str,
        request: Request,
    ) -> Result<Value> {
        device.check()?;
        if self.origin.is_empty() || self.origin == "null" {
            return Err(Refusal::FilePath.into());
        }
        let (paths, directory, selection) = match request {
            Request::Choose { mode, accept } => {
                let answer = tokio::select! {
                    ()=self.cancel.cancelled()=>return Ok(Value::Null),
                    answer=owner.files.choose(device,mode,accept)=>answer?,
                };
                let Some(answer) = answer else {
                    return Ok(Value::Null);
                };
                (
                    answer.paths.clone(),
                    mode == PreviewFileChooserMode::SelectFolder,
                    Some(answer),
                )
            }
            Request::Save { name } => (
                vec![owner.files.new_file(device, &name).await?],
                false,
                None,
            ),
            Request::Handles | Request::Edit { .. } => return Err(Refusal::FilePath.into()),
        };
        if paths.is_empty() || directory && paths.len() != 1 {
            return Err(Refusal::FilePath.into());
        }
        let pickers = &owner.pickers;
        let _delivery = pickers.drop.lock().await;
        let tag = format!("application/x-sidekicks-pick-{}", mint_uuid_v7());
        let point = self
            .evaluate(connection, pickers, json!([id, "arm", tag]))
            .await?;
        if !point["x"].is_number() || !point["y"].is_number() {
            return Err(Refusal::NoPage.into());
        }
        let entries = self
            .register(owner, device, paths.clone(), directory)
            .await?;
        let result = async {
            self.deliver(connection, device, &point, &tag, paths)
                .await?;
            let claimed = self
                .evaluate(connection, pickers, json!([id, "claimed", entries.len()]))
                .await?;
            if claimed != true {
                return Err(Refusal::NoPage.into());
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            pickers.disk.lock().await.withdraw(&entries);
            return Err(error);
        }
        if let Some(answer) = selection {
            answer.delivered();
        }
        Ok(json!(entries))
    }

    async fn deliver(
        &self,
        connection: &Connection,
        device: &DeviceInput,
        point: &Value,
        tag: &str,
        paths: Vec<PathBuf>,
    ) -> Result<()> {
        let data = json!({"items":[{"mimeType":tag,"data":"pick"}],
            "files":paths,"dragOperationsMask":1});
        let method = "Input.dispatchDragEvent";
        for phase in ["dragEnter", "dragOver", "drop"] {
            let event = json!({"type":phase,"x":point["x"],"y":point["y"],"data":data});
            let check = || {
                if self.cancel.is_cancelled() {
                    return Err(Refusal::NoPage.into());
                }
                Ok(())
            };
            let sent = connection
                .device_checked(&self.session, method, event, device, check)
                .await;
            if let Err(error) = sent {
                let cancel = json!({"type":"dragCancel","x":point["x"],"y":point["y"],
                    "data":{"items":[],"dragOperationsMask":0}});
                if let Err(error) = connection
                    .device_checked(&self.session, method, cancel, device, check)
                    .await
                {
                    tracing::debug!(error = error.as_ref(), "The picker drag was already gone");
                }
                return Err(error);
            }
        }
        Ok(())
    }
}
