//! Bounded UI input on one ACTL-owned page and one observed canvas.
use std::time::{Duration, Instant};

use actl_core::{CtlError, ErrorCode};
use chromiumoxide::{
    Page,
    cdp::browser_protocol::input::{
        DispatchKeyEventParams, DispatchKeyEventType, DispatchMouseEventParams,
        DispatchMouseEventType as Mouse, InsertTextParams, MouseButton,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    bridge,
    ops::{OP_DEFAULT_TIMEOUT_MS, declare_action, dur},
    session::{self, Paths},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    url: String,
    canvas: String,
    viewport: [u16; 2],
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Click { selector: String },
    Tap { at: [u16; 2] },
    Drag { from: [u16; 2], to: [u16; 2] },
    Text { text: String, editor: String },
}

impl Step {
    fn valid(&self) -> bool {
        match self {
            Self::Click { selector } => valid_selector(selector),
            Self::Tap { at } => at.iter().all(|&value| value < 16384),
            Self::Drag { from, to } => {
                from != to && from.iter().chain(to).all(|&value| value < 16384)
            }
            Self::Text { text, editor } => {
                valid_selector(editor)
                    && !text.is_empty()
                    && text.len() <= 2048
                    && !text.chars().any(char::is_control)
            }
        }
    }
}

fn valid_selector(selector: &str) -> bool {
    !selector.trim().is_empty() && selector.len() <= 512 && !selector.contains('\0')
}

pub fn execute(
    paths: &Paths,
    session_id: &str,
    encoded: &str,
    timeout_ms: Option<u64>,
) -> Result<Value, CtlError> {
    if encoded.len() > 64 * 1024 {
        return Err(CtlError::protocol("canvas plan exceeds 64 KiB"));
    }
    let plan: Plan = serde_json::from_str(encoded)
        .map_err(|error| CtlError::protocol(format!("invalid canvas plan: {error}")))?;
    if !(1..=64).contains(&plan.steps.len())
        || !plan.steps.iter().all(Step::valid)
        || !valid_selector(&plan.canvas)
        || plan.viewport.contains(&0)
        || plan.url.len() > 2048
        || !(plan.url.starts_with("https://") || plan.url.starts_with("http://"))
    {
        return Err(CtlError::protocol(
            "canvas plan requires HTTP(S) URL, canvas selector and 1..=64 valid steps",
        ));
    }
    actl_core::stop::check_current()?;
    let timeout = dur(timeout_ms, OP_DEFAULT_TIMEOUT_MS).min(Duration::from_secs(30));
    let started = Instant::now();
    let record = session::load(paths, session_id)?;
    let lane = bridge::open_lane(&record, None, timeout)?;
    let mut action = declare_action("browser-canvas", &format!("cdp:{session_id}"));
    action.executing();
    let mut timings = Vec::new();
    for (index, step) in plan.steps.iter().enumerate() {
        let step_start = Instant::now();
        let mut dispatch_started = false;
        let result = (|| {
            actl_core::stop::check_current()?;
            if started.elapsed() >= timeout {
                return Err(CtlError::new(
                    ErrorCode::Timeout,
                    "canvas batch deadline reached",
                ));
            }
            let point = observe(
                &lane.page,
                &plan,
                step,
                timeout.saturating_sub(started.elapsed()),
            )?;
            actl_core::stop::check_current()?;
            dispatch_started = true;
            match step {
                Step::Click { .. } | Step::Tap { .. } => gesture(&lane.page, point, point),
                Step::Drag { to, .. } => gesture(&lane.page, point, to.map(f64::from)),
                Step::Text { text, .. } => {
                    let page = lane.page.clone();
                    let params = InsertTextParams::new(text.clone());
                    bridge::block_on(
                        "canvas-text",
                        async move { page.execute(params).await },
                        Duration::from_secs(1),
                    )?
                    .map_err(|error| CtlError::internal(format!("canvas text: {error}")))?;
                    actl_core::stop::check_current()?;
                    finish_text(&lane.page)
                }
            }
        })();
        if let Err(error) = result {
            return Err(CtlError::with_evidence(
                error.code,
                error.message,
                json!({"delivered_steps":index,"failed_step":index+1,
                    "dispatch_started":dispatch_started,"verification":"not_performed","step_ms":timings}),
            ));
        }
        timings.push(step_start.elapsed().as_millis() as u64);
    }
    action.delivered();
    Ok(
        json!({"session_id":session_id,"delivered_steps":timings.len(),"step_ms":timings,
        "elapsed_ms":started.elapsed().as_millis() as u64,"verified":false}),
    )
}

fn observe(page: &Page, plan: &Plan, step: &Step, timeout: Duration) -> Result<[f64; 2], CtlError> {
    let (selector, points, editor) = match step {
        Step::Click { selector } => (Some(selector.as_str()), vec![], None),
        Step::Tap { at } => (None, vec![*at], None),
        Step::Drag { from, to } => (None, vec![*from, *to], None),
        Step::Text { editor, .. } => (None, vec![], Some(editor.as_str())),
    };
    let args = json!({"url":plan.url,"canvas":plan.canvas,"viewport":plan.viewport,"selector":selector,"points":points,"editor":editor});
    let script = format!(
        r#"JSON.stringify((a=>{{
        if(location.href!==a.url || innerWidth!==a.viewport[0] || innerHeight!==a.viewport[1]) return null;
        const unique=s=>{{const found=document.querySelectorAll(s);return found.length===1?found[0]:null;}};
        const canvas=unique(a.canvas);
        if(!(canvas instanceof HTMLCanvasElement) || !canvas.getClientRects().length) return null;
        const modal=[...document.querySelectorAll('dialog[open],[aria-modal="true"],[role="alertdialog"]')]
            .some(e=>e.getClientRects().length &&
                (e.matches('dialog[open],[role="alertdialog"]') || e.contains(document.activeElement)));
        if(modal) return null;
        if(a.editor){{
            const e=unique(a.editor);
            return e===document.activeElement && e &&
                (e instanceof HTMLTextAreaElement || e.isContentEditable) ? [0,0] : null;
        }}
        if(a.selector){{
            const e=unique(a.selector);
            if(!(e instanceof HTMLButtonElement) || e.disabled || e.getAttribute('aria-disabled')==='true') return null;
            const r=e.getBoundingClientRect(), x=r.x+r.width/2,y=r.y+r.height/2;
            return e.contains(document.elementFromPoint(x,y)) ? [x,y] : null;
        }}
        return a.points.every(([x,y])=>document.elementFromPoint(x,y)===canvas) ? a.points[0] : null;
    }})({args}))"#
    );
    let result = bridge::eval_json(page, &script, None, timeout)?;
    serde_json::from_value(result).map_err(|_| {
        CtlError::new(
            ErrorCode::NotActionable,
            "page, canvas, hit target or text focus changed",
        )
    })
}

fn mouse(page: &Page, kind: Mouse, at: [f64; 2], held: bool) -> Result<(), CtlError> {
    let params = DispatchMouseEventParams::builder()
        .r#type(kind)
        .x(at[0])
        .y(at[1])
        .button(MouseButton::Left)
        .buttons(u32::from(held))
        .click_count(1)
        .build()
        .map_err(CtlError::internal)?;
    let page = page.clone();
    bridge::block_on(
        "canvas-pointer",
        async move { page.execute(params).await },
        Duration::from_secs(1),
    )?
    .map_err(|error| CtlError::internal(format!("canvas pointer: {error}")))?;
    Ok(())
}

fn finish_text(page: &Page) -> Result<(), CtlError> {
    let page = page.clone();
    bridge::block_on(
        "canvas-commit-text",
        async move {
            for kind in [
                DispatchKeyEventType::RawKeyDown,
                DispatchKeyEventType::KeyUp,
            ] {
                let params = DispatchKeyEventParams::builder()
                    .r#type(kind)
                    .key("Escape")
                    .code("Escape")
                    .windows_virtual_key_code(27)
                    .build()
                    .map_err(CtlError::internal)?;
                page.execute(params)
                    .await
                    .map_err(|error| CtlError::internal(format!("canvas text commit: {error}")))?;
            }
            Ok::<(), CtlError>(())
        },
        Duration::from_secs(2),
    )?
}

fn gesture(page: &Page, from: [f64; 2], to: [f64; 2]) -> Result<(), CtlError> {
    mouse(page, Mouse::MouseMoved, from, false)?;
    actl_core::stop::check_current()?;
    let mut last = from;
    let result = (|| {
        mouse(page, Mouse::MousePressed, from, true)?;
        if from != to {
            for i in 1..=8 {
                actl_core::stop::check_current()?;
                let fraction = f64::from(i) / 8.0;
                last = std::array::from_fn(|axis| from[axis] + (to[axis] - from[axis]) * fraction);
                mouse(page, Mouse::MouseMoved, last, true)?;
                std::thread::sleep(Duration::from_millis(16));
            }
        }
        actl_core::stop::check_current()
    })();
    let release = mouse(page, Mouse::MouseReleased, last, false);
    result.and(release)
}
