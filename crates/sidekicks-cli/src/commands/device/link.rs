//! Only the interactive prompt sees the link and the six digits. The local
//! service owns the pairing, signs the comparison and enforces its expiry.

use std::io::Write;
use std::pin::pin;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use fast_qr::qr::QRBuilder;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::device::{
    ConfirmLink, ControlPlaneCallRequest as Request, DeviceLinkCancelRequest,
    DeviceLinkReadRequest, LinkComparison, LinkDigits, PairingId, StartedLink,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::{PlatformDescription, TrustName};
use sidekicks_platforms::{WallClock, WallClockTimer};
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;

use super::{CommandClient, CommandFailure, forward, one_line};
use crate::confirmation::{ConfirmationArgs, confirm};

/// Start once. Even on interruption, collect the accepted ID so we cancel only
/// this link. Never undo or repeat a confirmation whose answer may have been lost.
pub(super) async fn link(
    client: &CommandClient<'_>,
    prompt: &mut impl Write,
) -> anyhow::Result<String> {
    let uncanceled = CommandClient {
        cancel: &CancellationToken::new(),
        ..*client
    };
    if client.cancel.is_cancelled() {
        return Err(ClientError::Canceled.into());
    }
    let started: StartedLink = forward(
        &uncanceled,
        &Request::DeviceLinkStart {
            input: EmptyPayload {},
        },
    )
    .await?;
    let failure = match compare(client, prompt, &started).await {
        Ok(Some(input)) if !client.cancel.is_cancelled() => {
            let _: EmptyPayload = forward(client, &Request::DeviceLinkConfirm { input }).await?;
            return client.render(&serde_json::json!({"linked":true}), |_| {
                Ok("Device linked".to_owned())
            });
        }
        Ok(_) => None,
        Err(error) => {
            if matches!(
                error.downcast_ref::<CommandFailure>(),
                Some(CommandFailure::DeviceLinkExpired)
            ) || matches!(
                error.downcast_ref::<ClientError>(),
                Some(ClientError::Unavailable { .. })
            ) || matches!(
                error.downcast_ref::<ClientError>(),
                Some(ClientError::Remote(remote))
                    if remote.is_refusal(RefusalCode::DeviceLinkExpired)
            ) {
                return Err(error);
            }
            Some(error)
        }
    };
    let cancel = Request::DeviceLinkCancel {
        input: DeviceLinkCancelRequest {
            pairing_id: started.pairing_id,
        },
    };
    let canceled = forward::<EmptyPayload>(&uncanceled, &cancel).await;
    if let Some(error) = failure {
        canceled.with_context(|| format!("Could not cancel the link after {error:#}"))?;
        return Err(error);
    }
    canceled?;
    client.render(&serde_json::json!({"linked":false}), |_| {
        Ok("Nothing was linked. Make a new link to try again.".to_owned())
    })
}

async fn compare(
    client: &CommandClient<'_>,
    prompt: &mut impl Write,
    started: &StartedLink,
) -> anyhow::Result<Option<ConfirmLink>> {
    let timer = WallClockTimer::new()?;
    let expires = SystemTime::from(
        started
            .expires_at
            .timestamp()
            .context("Invalid device link expiry")?,
    );
    let url = started.url.as_str();
    anyhow::ensure!(one_line(url) == url, "Invalid device link");
    let qr = QRBuilder::new(url).build()?.to_str();
    if client.cancel.is_cancelled() {
        return Err(ClientError::Canceled.into());
    }
    if timer.now() >= expires {
        return Err(CommandFailure::DeviceLinkExpired.into());
    }
    writeln!(
        prompt,
        "Scan this code with the new device, or open this link on it.\n{qr}\n{url}"
    )?;
    timer.arm(expires)?;
    let mut expired = pin!(expiry(&timer, expires));
    let mut comparison = pin!(wait_for_proposal(client, &started.pairing_id));
    let mut countdown = interval(Duration::from_secs(1));
    countdown.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let (name, platform, digits) = loop {
        tokio::select! {
            biased;
            () = client.cancel.cancelled() => return Err(ClientError::Canceled.into()),
            end = &mut expired => {
                end?;
                return Err(CommandFailure::DeviceLinkExpired.into());
            },
            _ = countdown.tick() => {
                let remaining = expires.duration_since(timer.now()).unwrap_or_default();
                let seconds = remaining.as_millis().div_ceil(1000);
                write!(prompt, "\rExpires in {}:{:02} ", seconds / 60, seconds % 60)?;
                prompt.flush()?;
            }
            received = &mut comparison => {
                writeln!(prompt)?;
                break received?;
            }
        }
    };
    writeln!(
        prompt,
        "{} · {}",
        one_line(name.as_str()),
        one_line(platform.as_str())
    )?;
    let number = digits.as_str();
    let question = format!(
        "Do both screens show {} {} {}?",
        &number[..2],
        &number[2..4],
        &number[4..]
    );
    let ask = ConfirmationArgs { yes: false };
    let approved = tokio::select! {
        biased;
        end = &mut expired => {
            end?;
            return Err(CommandFailure::DeviceLinkExpired.into());
        },
        choice = confirm(&question, &ask, prompt, client.cancel) => choice?,
    };
    if timer.now() >= expires {
        return Err(CommandFailure::DeviceLinkExpired.into());
    }
    Ok(approved.then(|| ConfirmLink {
        pairing_id: started.pairing_id.clone(),
        digits,
    }))
}

async fn expiry(timer: &WallClockTimer, expires: SystemTime) -> std::io::Result<()> {
    loop {
        timer.wait().await?;
        if timer.now() >= expires {
            return Ok(());
        }
        timer.arm(expires)?;
    }
}

async fn wait_for_proposal(
    client: &CommandClient<'_>,
    pairing_id: &PairingId,
) -> anyhow::Result<(TrustName, PlatformDescription, LinkDigits)> {
    let request = Request::DeviceLinkRead {
        input: DeviceLinkReadRequest {
            pairing_id: pairing_id.clone(),
        },
    };
    loop {
        match forward(client, &request).await? {
            // The service already held this read while waiting for a proposal.
            LinkComparison::Waiting { .. } => {}
            LinkComparison::Ready {
                name,
                platform,
                digits,
            } => return Ok((name, platform, digits)),
        }
    }
}
