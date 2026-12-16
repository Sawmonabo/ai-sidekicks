//! Window turns in a distribution use the account service's in-memory sign-in. Only a
//! credential operation may run Codex against the mounted Windows home.

use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::account::read_folder::run_in_read_folder;
use sidekicks_provider::driver::contract::account::WindowTurnAnswer;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use super::{CODEX_WINDOW_TURN_DEADLINE, CODEX_WINDOW_TURN_LINE, compose_spend, exported_spend};
use crate::DESCRIPTOR;
use crate::account::CodexAccountLegs;
use crate::app_server_protocol::TURN_START_METHOD;
use crate::lifecycle::naming::{
    CODEX_SMALL_MODEL, CODEX_SMALL_MODEL_EFFORT, Pass, compose_quiet_turn, start_quiet_thread,
};
use crate::service::supervisor::CodexService;
use crate::session::detached_conversation::{
    CodexDetachedFrames, read_thread_frame, stop_detached_turn,
};
use crate::session::side_questions::copy_turn::{CopyFrameReading, CopyTurn, CopyTurnMeter};
use crate::thread::view::read_turn_id;

/// Keeps the connection and the empty folder alive until a canceled turn has been interrupted.
pub(super) async fn start(
    legs: &CodexAccountLegs,
    account: ProviderAccountId,
    guest: Arc<GuestHome>,
) -> Result<WindowTurnAnswer, DriverError> {
    let registry = Arc::clone(&legs.registry);
    let dependencies = Arc::clone(&legs.dependencies);
    let stop = CancellationToken::new();
    let _on_drop = stop.clone().drop_guard();
    let task = tokio::spawn(async move {
        let guest = &guest;
        registry
            .read_on_account_home(&account, Some(guest), |service| async move {
                run_in_read_folder(
                    &dependencies.data_folder,
                    Some(guest),
                    &[DESCRIPTOR.id, "window-start"],
                    async |folder| run_turn(&service, folder, &stop).await,
                )
                .await
            })
            .await
    });
    tokio::time::timeout(CODEX_WINDOW_TURN_DEADLINE, task)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .map_err(|error| DriverError::Internal(Box::new(error)))?
}

async fn run_turn(
    service: &CodexService,
    folder: &Path,
    stop: &CancellationToken,
) -> Result<WindowTurnAnswer, DriverError> {
    let (events, mut frames) = CodexDetachedFrames::new();
    let connection = service.open_detached_connection(events).await?;
    let (thread_id, _reply) = start_quiet_thread(
        &connection,
        service,
        folder,
        Some(CODEX_SMALL_MODEL.to_owned()),
        &Pass::Window,
    )
    .await?;
    if stop.is_cancelled() {
        return Ok(WindowTurnAnswer::Refused);
    }
    let exports = service
        .dependencies()
        .exports
        .window_thread(service.id(), &thread_id);
    let turn = compose_quiet_turn(
        thread_id.clone(),
        CODEX_WINDOW_TURN_LINE.to_owned(),
        Some(CODEX_SMALL_MODEL_EFFORT),
        None,
    );
    let started = connection.request(TURN_START_METHOD, &turn);
    tokio::pin!(started);
    let reply = tokio::select! {
        reply=&mut started=>reply?,
        ()=stop.cancelled()=>{
            stop_detached_turn(&connection,&thread_id,async{read_turn_id(&started.await?,TURN_START_METHOD)}).await;
            return Ok(WindowTurnAnswer::Refused);
        }
    };
    let turn_id = read_turn_id(&reply, TURN_START_METHOD)?;
    let mut meter = CopyTurnMeter::new(thread_id.clone(), Some(CODEX_SMALL_MODEL), None);
    let mut spend = Vec::new();
    let completed = loop {
        let frame = tokio::select! {
            frame=frames.recv()=>frame,
            ()=stop.cancelled()=>{
                stop_detached_turn(&connection,&thread_id,async{Ok(turn_id)}).await;
                return Ok(WindowTurnAnswer::Refused);
            }
        };
        let Some((method, params)) = frame else {
            break None;
        };
        match read_thread_frame(&mut meter, &method, &params) {
            CopyFrameReading::Usage(delta) => spend.push(compose_spend(
                delta.request.model_id,
                delta.request.speed,
                delta.axis_deltas,
            )?),
            CopyFrameReading::Ended(turn) => break Some(CopyTurn::is_completed(turn.as_ref())),
            CopyFrameReading::Reply(_) | CopyFrameReading::Other => {}
        }
    };
    let exported = lock(&exports);
    if !exported.is_empty() {
        return exported_spend(&exported);
    }
    if !spend.is_empty() {
        return Ok(WindowTurnAnswer::Spent(spend));
    }
    if completed == Some(false) {
        return Ok(WindowTurnAnswer::Refused);
    }
    Err(DriverError::Internal(
        "Codex's window-start turn reported no usage.".into(),
    ))
}
