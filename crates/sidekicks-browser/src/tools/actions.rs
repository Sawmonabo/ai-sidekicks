//! Resolve a snapshot reference in its original frame or an unambiguous selector in the main
//! document. Only `browser_evaluate` runs a supplied function, in the page's own JavaScript world.

mod drag;
mod target;
pub(crate) use target::frame_point;

use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

use super::output::{Output, quoted};
use super::{Admission, Cleanup};
use crate::cdp::{Connection, Page, Result, field};
use crate::snapshot::ResolvedRef;
use target::Action;

const ACTION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_WAIT_SECONDS: f64 = 30.0;

const FILL: &str = r"function(value){
    if(!this.isConnected || this.disabled || this.readOnly) throw Error('Field is not editable');
    this.focus();
    if(this.isContentEditable){
        const range=document.createRange();
        range.selectNodeContents(this);
        getSelection().removeAllRanges();
        getSelection().addRange(range);
    } else if (this.type==='range' || this.type==='date' || this.type==='color'){
        this.value=value;
        this.dispatchEvent(new Event('input',{bubbles:true}));
        this.dispatchEvent(new Event('change',{bubbles:true}));
        return false;
    } else this.select();
    return true;
}";

const SELECT: &str = r"function(values){
    const wanted=new Set(values);
    const options=Array.from(this.options).filter(item=>wanted.has(item.value)||wanted.has(item.label));
    if (!options.length) throw Error('No matching option');
    for(const item of this.options)item.selected=options.includes(item);
    this.dispatchEvent(new Event('input',{bubbles:true}));
    this.dispatchEvent(new Event('change',{bubbles:true}));
}";

static LAYOUT: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../sidekicks-daemon/js/dist/playwright/usKeyboardLayout.json"
    ))
    .expect("a bundled keyboard layout")
});
static EDITING: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../sidekicks-daemon/js/dist/playwright/macEditingCommands.json"
    ))
    .expect("bundled editing commands")
});

struct Element<'a> {
    admission: &'a Admission<'a>,
    connection: Arc<Connection>,
    reference: ResolvedRef,
}

impl Drop for Element<'_> {
    fn drop(&mut self) {
        let connection = Arc::clone(&self.connection);
        let session = self.reference.session.clone();
        let object = std::mem::take(&mut self.reference.object_id);
        tokio::spawn(async move {
            if let Err(error) = connection
                .call(
                    Some(&session),
                    "Runtime.releaseObject",
                    json!({"objectId":object}),
                )
                .await
            {
                tracing::debug!(
                    error = error.as_ref(),
                    "An action's execution context ended"
                );
            }
        });
    }
}

impl<'a> Element<'a> {
    async fn resolve(page: &Page, target: &str, admission: &'a Admission<'a>) -> Result<Self> {
        let reference = page
            .commands(Some(admission))
            .resolve_selector(target)
            .await?;
        Ok(Self {
            admission,
            connection: Arc::clone(&page.connection),
            reference,
        })
    }

    async fn call(&self, page: &Page, function: &str, args: Value) -> Result<Value> {
        let params = json!({
            "objectId":self.reference.object_id, "functionDeclaration":function, "arguments":[{"value":args}],
            "returnByValue":true, "awaitPromise":true, "userGesture":true
        });
        let answer = page
            .commands(Some(self.admission))
            .call(
                Some(&self.reference.session),
                "Runtime.callFunctionOn",
                params,
            )
            .await?;
        value(answer)
    }

    async fn move_mouse(
        &self,
        page: &Page,
        point: &Value,
        dragging: bool,
        modifiers: u8,
    ) -> Result<()> {
        let button = if dragging { "left" } else { "none" };
        page.commands(Some(self.admission))
            .send(
                "Input.dispatchMouseEvent",
                mouse_event(point, "mouseMoved", button, 0, modifiers),
            )
            .await?;
        Ok(())
    }

    async fn press(
        &self,
        page: &Page,
        point: &Value,
        button: &str,
        count: u8,
        modifiers: u8,
    ) -> Result<Cleanup> {
        Cleanup::with_release(
            page,
            &page.session,
            "Input.dispatchMouseEvent",
            mouse_event(point, "mousePressed", button, count, modifiers),
            mouse_event(point, "mouseReleased", button, count, modifiers),
            self.admission,
        )
        .await
        .map(|(guard, _)| guard)
    }

    async fn click(&self, page: &Page, point: &Value, args: &Value) -> Result<()> {
        let button = args["button"].as_str().unwrap_or("left");
        let count = if args["doubleClick"] == true { 2 } else { 1 };
        let modifiers = args["modifiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .fold(0, |bits, key| bits | modifier(key));
        self.move_mouse(page, point, false, modifiers).await?;
        for press in 1..=count {
            self.press(page, point, button, press, modifiers)
                .await?
                .finish()
                .await?;
        }
        Ok(())
    }

    async fn fill(&self, page: &Page, text: &str) -> Result<()> {
        self.point(page, Action::Edit).await?;
        if self.call(page, FILL, json!(text)).await? == true {
            if text.is_empty() {
                key(page, "Backspace", self.admission).await?;
            } else {
                page.commands(Some(self.admission))
                    .send("Input.insertText", json!({"text":text}))
                    .await?;
            }
        }
        Ok(())
    }
}

/// The shared debugger button mask for the press, movement or release.
pub(crate) fn mouse_event(
    point: &Value,
    kind: &str,
    button: &str,
    count: u8,
    modifiers: u8,
) -> Value {
    let buttons = match (kind, button) {
        ("mouseReleased", _) | (_, "none") => 0,
        (_, "right") => 2,
        (_, "middle") => 4,
        _ => 1,
    };
    json!({"type":kind,"x":point["x"],"y":point["y"],
        "button":button,"clickCount":count,"modifiers":modifiers,"buttons":buttons})
}

fn value(mut reply: Value) -> Result<Value> {
    if let Some(exception) = reply.get("exceptionDetails") {
        return Err(exception["exception"]["description"]
            .as_str()
            .or_else(|| exception["text"].as_str())
            .unwrap_or("The page rejected this call.")
            .to_owned()
            .into());
    }
    Ok(reply["result"]["value"].take())
}

pub(super) async fn bounds(page: &Page, target: &str, admission: &Admission<'_>) -> Result<Value> {
    let point = Element::resolve(page, target, admission)
        .await?
        .point(page, Action::Inspect)
        .await?;
    Ok(point.data)
}

pub(super) async fn evaluate(
    page: &Page,
    args: &Value,
    admission: &Admission<'_>,
) -> Result<String> {
    let function = field(args, "function")?;
    let result = if let Some(target) = args["target"].as_str() {
        Element::resolve(page, target, admission)
            .await?
            .call(
                page,
                &format!("function(){{return ({function})(this);}}"),
                Value::Null,
            )
            .await?
    } else {
        value(
            page.commands(Some(admission))
                .send(
                    "Runtime.evaluate",
                    json!({"expression":format!("({function})()"),
            "userGesture":true,"awaitPromise":true,"returnByValue":true}),
                )
                .await?,
        )?
    };
    Ok(serde_json::to_string_pretty(&result)?)
}

pub(super) async fn find(page: &crate::cdp::Commands<'_>, args: &Value) -> Result<String> {
    let expression = if let Some(regex) = args["regex"].as_str() {
        Regex::new(regex)?
    } else {
        Regex::new(&regex::escape(field(args, "text")?))?
    };
    let maximum = usize::try_from(args["maxResults"].as_u64().unwrap_or(100))?;
    let snapshot = page.snapshot().await?;
    Ok(snapshot
        .lines()
        .filter(|line| expression.is_match(line))
        .take(maximum)
        .collect::<Vec<_>>()
        .join("\n"))
}

const SHIFT: u8 = 8;
const KEY_EVENT: &str = "Input.dispatchKeyEvent";

fn resolve_key(key: &str) -> &str {
    match key {
        "ControlOrMeta" if sidekicks_platforms::browser_uses_editing_commands() => "Meta",
        "ControlOrMeta" => "Control",
        "\n" | "\r" => "Enter",
        _ => key,
    }
}

fn modifier(key: &str) -> u8 {
    match resolve_key(key) {
        "Alt" => 1,
        "Control" => 2,
        "Meta" => 4,
        "Shift" => SHIFT,
        _ => 0,
    }
}

/// Prefer a device's physical code, then a named key or a label on the main keyboard.
pub(crate) fn layout_key(physical: &str, key: &str) -> Option<(&'static str, &'static Value)> {
    let layout = LAYOUT.as_object().expect("a keyboard map");
    let key = resolve_key(key);
    layout
        .get_key_value(physical)
        .or_else(|| layout.get_key_value(key))
        .or_else(|| {
            layout.iter().find(|(_, item)| {
                (item["key"] == key || item["shiftKey"] == key)
                    && (key.len() != 1 || item.get("location").is_none())
            })
        })
        .map(|(code, item)| (code.as_str(), item))
}

struct Key {
    code: &'static str,
    label: &'static str,
    text: &'static str,
    virtual_code: &'static Value,
    location: u64,
}

impl Key {
    fn lookup(name: &str, modifiers: u8) -> Option<Self> {
        let (code, item) = layout_key("", name)?;
        // A literal already names the intended character. Only a physical key
        // such as Digit1 changes its label when Shift is held.
        let shifted = item["shiftKey"] == name || (code == name && modifiers & SHIFT != 0);
        let label = shifted
            .then(|| item["shiftKey"].as_str())
            .flatten()
            .or_else(|| item["key"].as_str())?;
        let text = match modifiers {
            0 | SHIFT if label.chars().count() == 1 => label,
            0 | SHIFT => item["text"].as_str().unwrap_or_default(),
            _ => "",
        };
        let virtual_code = shifted
            .then(|| item.get("shiftKeyCode"))
            .flatten()
            .or_else(|| item.get("keyCodeWithoutLocation"))
            .unwrap_or(&item["keyCode"]);
        Some(Self {
            code,
            label,
            text,
            virtual_code,
            location: item["location"].as_u64().unwrap_or_default(),
        })
    }

    fn events(&self, held: u8, chord: &str) -> (Value, Value) {
        let release = json!({
            "type":"keyUp", "modifiers":held, "key":self.label, "code":self.code,
            "windowsVirtualKeyCode":self.virtual_code, "location":self.location,
            "isKeypad":self.location == 3
        });
        let mut press = release.clone();
        press["type"] = if self.text.is_empty() {
            "rawKeyDown"
        } else {
            "keyDown"
        }
        .into();
        press["modifiers"] = (held | modifier(self.label)).into();
        press["text"] = self.text.into();
        press["unmodifiedText"] = self.text.into();
        if sidekicks_platforms::browser_uses_editing_commands()
            && let Some(commands) = EDITING.get(chord)
        {
            press["commands"] = if commands.is_array() {
                commands.clone()
            } else {
                json!([commands])
            };
        }
        (press, release)
    }
}

// Keep the common single key inline. A chord owes a release for every accepted
// press, including the one whose debugger reply we may still be waiting for.
#[derive(Default)]
struct PressedKeys {
    current: Option<Cleanup>,
    earlier: Vec<Cleanup>,
    retrying: bool,
}

impl PressedKeys {
    async fn press(
        &mut self,
        page: &Page,
        key: &Key,
        held: u8,
        chord: &str,
        admission: &Admission<'_>,
    ) -> Result<()> {
        let (press, release) = key.events(held, chord);
        page.connection
            .call_checked(
                Some(&page.session),
                KEY_EVENT,
                press,
                Some(admission),
                || {
                    let guard = Cleanup::new(page, page.session.clone(), KEY_EVENT, release);
                    if let Some(previous) = self.current.replace(guard) {
                        self.earlier.push(previous);
                    }
                    Ok(())
                },
            )
            .await?;
        Ok(())
    }

    async fn drain(
        current: &mut Option<Cleanup>,
        earlier: &mut Vec<Cleanup>,
        retrying: &mut bool,
        mut result: Result<()>,
    ) -> Result<()> {
        while let Some(guard) = current.as_mut() {
            if let Some(params) = guard.parameters.clone()
                && let Err(error) = guard.end(params, None, || Ok(())).await
            {
                if result.is_ok() {
                    result = Err(error);
                } else {
                    tracing::debug!(error = error.as_ref(), "Another key release failed");
                }
                // Acceptance clears the parameters even if the reply fails. Only an
                // unsubmitted release gets a final attempt, including across cancellation.
                if guard.parameters.is_some() && !*retrying {
                    *retrying = true;
                    continue;
                }
            }
            // Never let Cleanup spawn a separate retry behind the next modifier.
            guard.parameters = None;
            *retrying = false;
            *current = earlier.pop();
        }
        result
    }
}

impl Drop for PressedKeys {
    fn drop(&mut self) {
        if self.earlier.is_empty()
            && self
                .current
                .as_ref()
                .is_none_or(|guard| guard.parameters.is_none())
        {
            return;
        }
        // A single task preserves reverse order even when canceled mid-chord.
        let mut current = self.current.take();
        let mut earlier = std::mem::take(&mut self.earlier);
        let mut retrying = self.retrying;
        tokio::spawn(async move {
            if let Err(error) = Self::drain(&mut current, &mut earlier, &mut retrying, Ok(())).await
            {
                tracing::debug!(error = error.as_ref(), "Could not release a canceled key");
            }
        });
    }
}

async fn key(page: &Page, chord: &str, admission: &Admission<'_>) -> Result<()> {
    let mut held = 0;
    let mut prefix = Vec::new();
    let mut name = chord;
    // A plus at the start of a token is the literal key, as in Control++.
    while let Some((part, rest)) = name.split_once('+').filter(|(part, _)| !part.is_empty()) {
        let key = Key::lookup(part, held).ok_or_else(|| format!("Unknown key '{part}'."))?;
        let mask = modifier(key.label);
        if mask == 0 || held & mask != 0 {
            return Err(format!("Invalid modifier '{part}'.").into());
        }
        prefix.push((key, held));
        held |= mask;
        name = rest;
    }
    let Some(key) = Key::lookup(name, held) else {
        if name.chars().count() != 1 {
            return Err(format!("Unknown key '{name}'.").into());
        }
        page.commands(Some(admission))
            .send("Input.insertText", json!({"text":name}))
            .await?;
        return Ok(());
    };
    let mut pressed = PressedKeys::default();
    let result = async {
        for (part, before) in prefix {
            pressed
                .press(page, &part, before, part.code, admission)
                .await?;
        }
        pressed.press(page, &key, held, chord, admission).await
    }
    .await;
    PressedKeys::drain(
        &mut pressed.current,
        &mut pressed.earlier,
        &mut pressed.retrying,
        result,
    )
    .await
}

async fn field_value(page: &Page, args: &Value, admission: &Admission<'_>) -> Result<String> {
    let target = field(args, "target")?;
    let locator = page.commands(Some(admission)).locator(target).await?;
    let element = Element::resolve(page, target, admission).await?;
    let text = field(args, "value")?;
    let action = match field(args, "type")? {
        "checkbox" | "radio" => {
            let checked = text == "true" || args["type"] == "radio";
            if element
                .call(page, "function(){return this.checked;}", Value::Null)
                .await?
                != checked
            {
                let point = element.point(page, Action::Click).await?;
                element.click(page, &point.data, args).await?;
                point.finish(page, admission).await?;
            }
            if checked {
                "check()".to_owned()
            } else {
                "uncheck()".to_owned()
            }
        }
        "combobox" => {
            element.point(page, Action::Edit).await?;
            element.call(page, SELECT, json!([text])).await?;
            format!("selectOption({})", quoted(text))
        }
        _ => {
            element.fill(page, text).await?;
            format!("fill({})", quoted(text))
        }
    };
    Ok(format!("await page.{locator}.{action};"))
}

pub(super) async fn wait(
    page: &Page,
    args: &Value,
    admission: &Admission<'_>,
    output: &mut Output,
) -> Result<()> {
    let requested = args["time"].as_f64().filter(|time| *time != 0.0);
    let seconds = requested.map(|time| time.min(MAX_WAIT_SECONDS));
    let duration = seconds.map(Duration::try_from_secs_f64).transpose()?;
    let text = args["text"].as_str().filter(|text| !text.is_empty());
    let gone = args["textGone"].as_str().filter(|text| !text.is_empty());
    if text.is_some() || gone.is_some() {
        let timeout = duration.unwrap_or(ACTION_TIMEOUT);
        let commands = page.commands(Some(admission));
        let visible = admission
            .wait(tokio::time::timeout(
                timeout,
                commands.wait_for_text(text, gone),
            ))
            .await?
            .map_err(|_elapsed| format!("Timeout {}ms exceeded.", timeout.as_millis()))??;
        let (matched, state) = if visible {
            (text, "visible")
        } else {
            (gone, "hidden")
        };
        let matched = matched.ok_or("The page returned an unexpected text condition.")?;
        output.result(format_args!("Waited for {matched}"));
        output.code(format_args!(
            "await page.getByText({}).first().waitFor({{ state: '{state}' }});",
            serde_json::to_string(matched)?
        ));
    } else if let (Some(requested), Some(seconds), Some(duration)) = (requested, seconds, duration)
    {
        admission.wait(tokio::time::sleep(duration)).await?;
        if requested > MAX_WAIT_SECONDS {
            output.result(format_args!("Waited for {seconds} seconds (requested {requested}, maximum is {MAX_WAIT_SECONDS})"));
        } else {
            output.result(format_args!("Waited for {seconds} seconds"));
        }
        output.code(format_args!(
            "await new Promise(f => setTimeout(f, {seconds} * 1000));"
        ));
    } else {
        return Err("Either time, text or textGone must be provided".into());
    }
    Ok(())
}

pub(super) async fn perform(
    page: &Page,
    name: &str,
    args: &Value,
    uploads: super::uploads::Uploads,
    admission: &Admission<'_>,
) -> Result<String> {
    match name {
        "browser_emulate_media" => {
            let features = [
                ("colorScheme", "prefers-color-scheme"),
                ("forcedColors", "forced-colors"),
                ("reducedMotion", "prefers-reduced-motion"),
                ("contrast", "prefers-contrast"),
            ]
            .into_iter()
            .filter_map(|(key, name)| {
                args.get(key)
                    .map(|value| json!({"name":name,"value":value.as_str().unwrap_or_default()}))
            })
            .collect::<Vec<_>>();
            page.commands(Some(admission))
                .send(
                    "Emulation.setEmulatedMedia",
                    json!({"media":args["media"].as_str().unwrap_or_default(),"features":features}),
                )
                .await?;
            return Ok(format!("await page.emulateMedia({args});"));
        }
        "browser_fill_form" => {
            let mut code = Vec::new();
            for item in args["fields"].as_array().into_iter().flatten() {
                code.push(field_value(page, item, admission).await?);
            }
            return Ok(code.join("\n"));
        }
        "browser_press_key" => {
            let chord = field(args, "key")?;
            key(page, chord, admission).await?;
            return Ok(format!("await page.keyboard.press({});", quoted(chord)));
        }
        _ => {}
    }
    let target = field(
        args,
        if name == "browser_drag" {
            "startTarget"
        } else {
            "target"
        },
    )?;
    let locator = page.commands(Some(admission)).locator(target).await?;
    let element = Element::resolve(page, target, admission).await?;
    let action = match name {
        "browser_hover" => {
            let point = element.point(page, Action::Hover).await?;
            element.move_mouse(page, &point.data, false, 0).await?;
            point.finish(page, admission).await?;
            "hover()".to_owned()
        }
        "browser_click" => {
            let point = element.point(page, Action::Click).await?;
            element.click(page, &point.data, args).await?;
            point.finish(page, admission).await?;
            if args["doubleClick"] == true {
                "dblclick()".to_owned()
            } else {
                "click()".to_owned()
            }
        }
        "browser_select_option" => {
            element.point(page, Action::Edit).await?;
            element.call(page, SELECT, args["values"].clone()).await?;
            format!("selectOption({})", args["values"])
        }
        "browser_type" => {
            let text = field(args, "text")?;
            let action = if args["slowly"] == true {
                element.point(page, Action::Edit).await?;
                element
                    .call(page, "function(){ this.focus(); }", Value::Null)
                    .await?;
                for character in text.chars() {
                    key(page, character.encode_utf8(&mut [0; 4]), admission).await?;
                }
                "pressSequentially"
            } else {
                element.fill(page, text).await?;
                "fill"
            };
            let mut code = format!("await page.{locator}.{action}({});", quoted(text));
            if args["submit"] == true {
                key(page, "Enter", admission).await?;
                write!(code, "\nawait page.{locator}.press('Enter');")?;
            }
            return Ok(code);
        }
        "browser_drop" => {
            let hit = element.point(page, Action::Drag).await?;
            let point = &hit.data;
            let items = args["data"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(mime, value)| json!({"mimeType":mime,"data":value}))
                .collect::<Vec<_>>();
            let data = json!({"items":items,"files":uploads.paths,"dragOperationsMask":1});
            let accept = page
                .input_owner()
                .files
                .retain_on_accept(Some(&element.reference.frame), uploads.copies)?;
            drag::drop_at(page, admission, point, &data, None, accept).await?;
            "drop()".to_owned()
        }
        "browser_drag" => {
            let end = field(args, "endTarget")?;
            let destination = Element::resolve(page, end, admission).await?;
            let end_locator = page.commands(Some(admission)).locator(end).await?;
            element.drag_to(page, &destination).await?;
            format!("dragTo(page.{end_locator})")
        }
        _ => return Err(format!("No such browser tool: {name}.").into()),
    };
    Ok(format!("await page.{locator}.{action};"))
}
