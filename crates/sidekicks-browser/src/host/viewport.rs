//! Keep the original page size through a sequence of zooms. The native host fits its
//! own views and applies the committed zoom separately.

use std::sync::Mutex;

use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::preview::page::PreviewZoomFactor;
use sidekicks_std::mutex_lock::lock;

use crate::cdp::{Commands, Result};

/// The page's size and pixel ratio at 100% zoom.
#[derive(Clone, Copy, Deserialize)]
pub(crate) struct Metrics {
    width: u32,
    height: u32,
    scale: f64,
}

/// No override until the first zoom or explicit resize of this target.
#[derive(Default)]
pub(crate) struct Headless(Mutex<Option<Metrics>>);

impl Commands<'_> {
    /// Keep background pages actionable without changing their default viewport or media.
    pub(crate) async fn prepare_display(&self, zoom: PreviewZoomFactor) -> Result<()> {
        self.send(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled":true}),
        )
        .await?;
        if self.headless.is_some() {
            self.send(
                "Page.setInterceptFileChooserDialog",
                json!({"enabled":true}),
            )
            .await?;
            self.zoom(zoom).await?;
        }
        Ok(())
    }

    /// Reapply the saved size, measuring it only before the very first override.
    pub(crate) async fn zoom(&self, zoom: PreviewZoomFactor) -> Result<()> {
        let Some(headless) = &self.headless else {
            return Ok(());
        };
        let held = *lock(&headless.0);
        let metrics = match held {
            Some(metrics) => metrics,
            None if Some(zoom) == PreviewZoomFactor::new(1.0) => return Ok(()),
            None => self.viewport_metrics().await?,
        };
        self.override_metrics(metrics, zoom.get()).await
    }

    /// Desktop fits the requested size into its pane. Only a background window may be resized.
    pub(crate) async fn resize(
        &self,
        width: u32,
        height: u32,
        zoom: PreviewZoomFactor,
    ) -> Result<()> {
        let factor = if self.headless.is_some() {
            let window = self
                .call(
                    None,
                    "Browser.getWindowForTarget",
                    json!({"targetId":self.target}),
                )
                .await?;
            let id = window["windowId"]
                .as_i64()
                .ok_or("The browser couldn't find the page's window.")?;
            self.call(
                None,
                "Browser.setWindowBounds",
                json!({"windowId":id,"bounds":{"width":width,"height":height}}),
            )
            .await?;
            zoom.get()
        } else {
            1.0
        };
        self.override_metrics(
            Metrics {
                width,
                height,
                scale: 1.0,
            },
            factor,
        )
        .await
    }

    async fn override_metrics(&self, metrics: Metrics, factor: f64) -> Result<()> {
        if metrics.width == 0 || metrics.height == 0 || metrics.scale <= 0.0 {
            return Err("The browser returned an invalid page size.".into());
        }
        let width = dimension(metrics.width, factor);
        let height = dimension(metrics.height, factor);
        self.send(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width":width, "height":height, "screenWidth":width, "screenHeight":height,
                "mobile":false, "deviceScaleFactor":metrics.scale * factor
            }),
        )
        .await?;
        if let Some(headless) = &self.headless {
            *lock(&headless.0) = Some(metrics);
        }
        Ok(())
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "A positive u32 divided by a preset between 0.5 and 2 rounds to at most twice u32::MAX."
)]
fn dimension(pixels: u32, factor: f64) -> u64 {
    (f64::from(pixels) / factor).round().max(1.0) as u64
}
