//! Page actions execute in a separate JavaScript world. Selectors and user-supplied data
//! travel as arguments. Chromium dispatches the actual input events.

use crate::cdp::{Page, Result, field};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde_json::{Map, Value, json};
use sidekicks_workflow::engine::ports::browser::PageAction;

const WAIT: &str = r"async function(selector) {
    if (document.querySelector(selector)) return true;
    return await new Promise(resolve => {
        const observer = new MutationObserver(() => {
            if (document.querySelector(selector)) finish(true);
        });
        const timer = setTimeout(() => finish(false), 25000);
        function finish(found) { observer.disconnect(); clearTimeout(timer); resolve(found); }
        observer.observe(document, { childList:true, subtree:true, attributes:true });
    });
}";

const EXTRACT: &str = r"function({selector,fields}) {
    const options = Object.entries(fields);
    return Array.from(document.querySelectorAll(selector), match => {
        if (!options.length) return {text: match.textContent.trim()};
        return Object.fromEntries(options.map(([key, spec]) => {
            const path = typeof spec === 'string' ? spec : spec.selector;
            const node = path && path !== ':scope' ? match.querySelector(path) : match;
            if (!node) return [key,null];
            return [key, spec.attribute ? node.getAttribute(spec.attribute) : node.textContent.trim()];
        }));
    });
}";

const LOCATE: &str = r"async function(selector) {
    const at = performance.now();
    while (performance.now()-at < 25000) {
        const element = document.querySelector(selector);
        if (element && !element.matches(':disabled, [aria-disabled=true]')) {
            element.scrollIntoView({block:'center',inline:'center',behavior:'instant'});
            const first = element.getBoundingClientRect();
            await new Promise(requestAnimationFrame);
            const box = element.getBoundingClientRect();
            const x=(Math.max(0, box.left) + Math.min(innerWidth,box.right)) / 2;
            const y=(Math.max(0, box.top) + Math.min(innerHeight,box.bottom)) / 2;
            if (box.width && box.height && first.top === box.top && first.left === box.left &&
                element.contains(document.elementFromPoint(x,y))) return {x,y};
        }
        await new Promise(resolve=>setTimeout(resolve,50));
    }
    return null;
}";

const FOCUS: &str = r"function(selector) {
    const element = document.querySelector(selector);
    if (!element || element.readOnly || element.disabled) return false;
    element.focus();
    if (element.isContentEditable) {
        const range = document.createRange();
        range.selectNodeContents(element);
        getSelection().removeAllRanges();
        getSelection().addRange(range);
    } else if (element instanceof HTMLTextAreaElement ||
        element instanceof HTMLInputElement && ['text','search','tel','url','password','email','number'].includes(element.type)) {
        element.select();
    } else return false;
    return document.activeElement === element;
}";

const SUBMIT: &str = r"function(selector) {
    const element = document.querySelector(selector);
    const form = element?.form || element?.closest('form');
    if (!form) return false;
    const submitter = ['submit','image'].includes(element.type) ? element : undefined;
    HTMLFormElement.prototype.requestSubmit.call(form, submitter);
    return true;
}";

/// The isolated world's exact command parameters, including the script and structured argument.
pub(crate) fn evaluation(context: &Value, function: &str, argument: &Value) -> Value {
    json!({
        "executionContextId":context, "functionDeclaration":function,
        "arguments":[{"value":argument}], "awaitPromise":true, "returnByValue":true,
    })
}

impl Page {
    /// Runs a fixed function in an isolated world with its own structured argument.
    pub(crate) async fn evaluate(&self, function: &str, argument: Value) -> Result<Value> {
        let tree = self.send("Page.getFrameTree", json!({})).await?;
        let frame = field(&tree["frameTree"]["frame"], "id")?;
        let context = self
            .send(
                "Page.createIsolatedWorld",
                json!({
                    "frameId":frame,"worldName":"sidekicks-workflow"
                }),
            )
            .await?;
        let params = evaluation(&context["executionContextId"], function, &argument);
        let result = self.send("Runtime.callFunctionOn", params).await?;
        if result.get("exceptionDetails").is_some() {
            return Err(
                "The page couldn't perform this action. Check the selector and fields.".into(),
            );
        }
        Ok(result["result"]["value"].clone())
    }

    /// Waits for a matching node using a bounded mutation observer.
    pub(crate) async fn wait_for_selector(&self, selector: &str) -> Result<()> {
        if self.evaluate(WAIT, json!(selector)).await? != true {
            return Err("No element matched the selector in time.".into());
        }
        Ok(())
    }

    /// Builds one result object per matching DOM node.
    pub(crate) async fn extract(
        &self,
        selector: &str,
        fields: &Map<String, Value>,
    ) -> Result<Vec<Value>> {
        if fields.values().any(|value| {
            !(value.is_string()
                || value.is_object()
                    && value.get("selector").is_none_or(Value::is_string)
                    && value.get("attribute").is_none_or(Value::is_string))
        }) {
            return Err(
                "Each field needs a CSS selector or an object with selector and attribute.".into(),
            );
        }
        let rows = self
            .evaluate(EXTRACT, json!({"selector":selector,"fields":fields}))
            .await?;
        let Value::Array(items) = rows else {
            return Err("The page didn't return any records.".into());
        };
        Ok(items)
    }

    /// Captures PNG bytes for the workflow’s binary output.
    pub(crate) async fn screenshot(&self, full_page: bool) -> Result<Vec<u8>> {
        let mut params =
            json!({"format":"png","fromSurface":true,"captureBeyondViewport":full_page});
        if full_page {
            let metrics = self.send("Page.getLayoutMetrics", json!({})).await?;
            let size = &metrics["cssContentSize"];
            params["clip"] =
                json!({"x":0,"y":0,"width":size["width"],"height":size["height"],"scale":1});
        }
        let result = self.send("Page.captureScreenshot", params).await?;
        Ok(BASE64_STANDARD.decode(field(&result, "data")?)?)
    }

    /// Sends a selector-based workflow action to this page.
    pub(crate) async fn act(&self, selector: &str, action: PageAction<'_>) -> Result<()> {
        if matches!(action, PageAction::Submit) {
            self.wait_for_selector(selector).await?;
            if self.evaluate(SUBMIT, json!(selector)).await? != true {
                return Err("The selected element has no form.".into());
            }
            return Ok(());
        }
        let point = self.evaluate(LOCATE, json!(selector)).await?;
        if !point.is_object() {
            return Err("No visible, enabled element matched the selector in time.".into());
        }
        if let PageAction::Type(text) = action {
            if self.evaluate(FOCUS, json!(selector)).await? != true {
                return Err("The selected element isn't editable.".into());
            }
            self.send("Input.insertText", json!({"text":text})).await?;
            return Ok(());
        }
        for (kind, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
            self.send("Input.dispatchMouseEvent",json!({
                "type":kind,"x":point["x"],"y":point["y"],"button":"left","buttons":buttons,"clickCount":1,
            })).await?;
        }
        Ok(())
    }
}
