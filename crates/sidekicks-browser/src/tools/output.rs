//! Agent files live and expire with the session. A supplied file name never selects a directory.

use std::path::{Path, PathBuf};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use rmcp::model::ContentBlock;
use serde_json::{Value, json};
use sidekicks_contracts::preview::page::PreviewPage;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use tokio::io::AsyncWriteExt as _;

use crate::cdp::{Page, Result, field};
use crate::pages::Session;

/// A JavaScript single-quoted argument for the action transcript.
pub(super) fn quoted(value: &str) -> String {
    format!(
        "'{}'",
        value
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    )
}

pub(super) struct Output {
    folder: PathBuf,
    sections: Vec<String>,
    image: Option<ContentBlock>,
    acted: bool,
}

impl Output {
    pub(super) fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            sections: Vec::new(),
            image: None,
            acted: false,
        }
    }

    pub(super) fn result(&mut self, text: impl std::fmt::Display) {
        self.sections.push(format!("### Result\n{text}"));
    }

    pub(super) fn code(&mut self, text: impl std::fmt::Display) {
        self.acted = true;
        self.sections
            .push(format!("### Ran Playwright code\n```js\n{text}\n```"));
    }

    pub(super) const fn acted(&self) -> bool {
        self.acted
    }

    pub(super) fn modal(&mut self, text: &str) {
        self.sections.push(format!("### Modal state\n{text}"));
    }

    pub(super) fn tabs(&mut self, session: &Session) {
        let frame = session.list();
        let active = usize::try_from(frame.active_index.get()).ok();
        let listing = frame
            .pages
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let mark = if Some(index) == active {
                    " (current)"
                } else {
                    ""
                };
                format!("- {index}:{mark} [{}]({})", tab.title, tab.address.as_str())
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.sections.push(format!("### Open tabs\n{listing}"));
    }

    pub(super) fn page(&mut self, tab: &PreviewPage) {
        let title = if tab.title.is_empty() {
            String::new()
        } else {
            format!("\n- Page Title: {}", tab.title)
        };
        self.sections.push(format!(
            "### Page\n- Page URL: {}{title}",
            tab.address.as_str()
        ));
    }

    async fn save(&self, requested: Option<&str>, extension: &str, bytes: &[u8]) -> Result<String> {
        let folder = self.folder.clone();
        tokio::task::spawn_blocking(move || {
            sidekicks_platforms::create_missing_private_folders(&folder)
        })
        .await??;
        let name = if let Some(name) = requested {
            if Path::new(name).file_name() != Some(name.as_ref()) || name.contains(['/', '\\', ':'])
            {
                return Err("Use a file name without a folder.".into());
            }
            name.to_owned()
        } else {
            format!("page-{}.{extension}", mint_uuid_v7())
        };
        let path = self.folder.join(name);
        let mut file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .await?;
        file.write_all(bytes).await?;
        file.flush().await?;
        Ok(path.to_string_lossy().into_owned())
    }

    pub(super) async fn text_or_file(&mut self, args: &Value, text: String) -> Result<()> {
        if let Some(name) = args["filename"].as_str() {
            let path = self.save(Some(name), "txt", text.as_bytes()).await?;
            self.result(format_args!("[Result]({path})"));
        } else {
            self.result(text);
        }
        Ok(())
    }

    pub(super) async fn snapshot(
        &mut self,
        page: &crate::cdp::Commands<'_>,
        args: &Value,
        inline: bool,
    ) -> Result<()> {
        let text = if inline {
            page.snapshot_options(
                args["target"].as_str(),
                args["depth"].as_u64(),
                args["boxes"] == true,
            )
            .await?
        } else {
            page.snapshot().await?
        };
        let body = if inline && !args["filename"].is_string() {
            format!("```yaml\n{text}\n```")
        } else {
            let path = self
                .save(args["filename"].as_str(), "yml", text.as_bytes())
                .await?;
            format!("- [Snapshot]({path})")
        };
        self.sections.push(format!("### Snapshot\n{body}"));
        Ok(())
    }

    pub(super) async fn screenshot(
        &mut self,
        page: &Page,
        args: &Value,
        admission: &super::Admission<'_>,
    ) -> Result<()> {
        let kind = args["type"].as_str().unwrap_or("png");
        let full = args["fullPage"] == true;
        let mut command = json!({"format":kind,"fromSurface":true,"captureBeyondViewport":full});
        if let Some(target) = args["target"].as_str() {
            let mut bounds = super::actions::bounds(page, target, admission).await?;
            bounds["scale"] = 1.into();
            command["clip"] = bounds;
        } else if full {
            let metrics = page
                .commands(Some(admission))
                .send("Page.getLayoutMetrics", json!({}))
                .await?;
            let size = &metrics["cssContentSize"];
            command["clip"] =
                json!({"x":0,"y":0,"width":size["width"],"height":size["height"],"scale":1});
        }
        let screenshot = page
            .commands(Some(admission))
            .send("Page.captureScreenshot", command)
            .await?;
        let data = field(&screenshot, "data")?;
        let bytes = BASE64_STANDARD.decode(data)?;
        let path = self.save(args["filename"].as_str(), kind, &bytes).await?;
        self.result(format_args!("- [Screenshot]({path})"));
        self.image = Some(serde_json::from_value(
            json!({"type":"image","data":data,"mimeType":format!("image/{kind}")}),
        )?);
        Ok(())
    }

    pub(super) fn finish(self) -> Vec<ContentBlock> {
        let mut content = vec![ContentBlock::text(self.sections.join("\n"))];
        content.extend(self.image);
        content
    }
}
