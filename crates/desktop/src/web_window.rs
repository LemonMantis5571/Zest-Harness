//! A separate system webview process. Only the desktop's private stdin can issue typed actions.
use crate::visual::{self, Visual};
use crate::web_content::{ARTIFACT, BROWSER, RENDER, Reply};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    io::{self, BufRead, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::{Window, WindowBuilder},
};
use wry::{
    WebContext, WebView, WebViewBuilder,
    http::{Request, Response},
};
use zest_core::{
    BrowserAction, BrowserRequest,
    html::{HTML_CSP, HtmlDocument},
    tools::browser_dom::{decode_eval_result, page_action},
};

enum Command {
    Browser(BrowserRequest),
    /// Where the window goes inside Zest's window, or `None` to hide it.
    Place(Option<crate::browser_pane::Place>),
    Loaded(u64, String),
    Close,
}

/// One line from Zest: a placement (no reply) or a browser action.
fn read_command(line: &[u8]) -> Result<Command, String> {
    let value = serde_json::from_slice::<Value>(line).map_err(|e| e.to_string())?;
    if let Some(place) = value.get("place") {
        return serde_json::from_value(place.clone())
            .map(Command::Place)
            .map_err(|e| e.to_string());
    }
    BrowserRequest::from_value(&value).map(Command::Browser)
}
const MAX_COMMAND: u64 = 4 * 1024 * 1024;
fn read_line(input: &mut impl BufRead) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    input
        .take(MAX_COMMAND + 1)
        .read_until(b'\n', &mut line)
        .map_err(|e| e.to_string())?;
    if line.len() as u64 > MAX_COMMAND || (!line.is_empty() && line.last() != Some(&b'\n')) {
        return Err("Web window command exceeds its limit or is incomplete".into());
    }
    Ok((!line.is_empty()).then_some(line))
}
fn reply(result: Reply) {
    let mut stdout = io::stdout().lock();
    if serde_json::to_writer(&mut stdout, &result).is_ok() {
        let _ = stdout.write_all(b"\n");
        let _ = stdout.flush();
    }
}

pub fn dispatch() -> bool {
    let Some(mode) = std::env::args_os().nth(1) else {
        return false;
    };
    let shown = if mode == ARTIFACT {
        Some(Shown::Html)
    } else if mode == RENDER {
        Some(Shown::Visual)
    } else if mode == BROWSER {
        None
    } else {
        return false;
    };
    if let Err(e) = run(shown) {
        reply(Err(e));
    }
    true
}

fn build(builder: WebViewBuilder<'_>, window: &Window) -> Result<WebView, String> {
    let builder = builder
        .with_devtools(false)
        .with_clipboard(false)
        .with_permission_handler(|_| wry::PermissionResponse::Deny)
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .with_download_started_handler(|_, _| false);
    #[cfg(windows)]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        builder.with_default_context_menus(false)
    };
    #[cfg(target_os = "linux")]
    {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder
            .build_gtk(window.default_vbox().ok_or("Missing window container")?)
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "linux"))]
    builder.build(window).map_err(|e| e.to_string())
}

fn external_url(raw: &str) -> bool {
    url::Url::parse(raw)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
}

#[derive(Clone, Copy)]
enum Shown {
    Html,
    Visual,
}

/// What a document window shows: the title, the page, and whether it may load the libraries.
struct Page {
    title: String,
    html: String,
    libraries: bool,
}

fn read_page(shown: Shown, line: &[u8]) -> Result<Page, String> {
    Ok(match shown {
        Shown::Html => {
            let doc = serde_json::from_slice::<HtmlDocument>(line).map_err(|e| e.to_string())?;
            Page { title: doc.title().to_owned(), html: doc.isolated_html(), libraries: false }
        }
        Shown::Visual => {
            let visual = serde_json::from_slice::<Visual>(line).map_err(|e| e.to_string())?;
            visual.validate()?;
            Page { title: visual.title(), html: visual.page()?, libraries: true }
        }
    })
}

fn run(shown: Option<Shown>) -> Result<(), String> {
    let artifact = shown.is_some();
    let document = match shown {
        Some(shown) => {
            let line = read_line(&mut io::stdin().lock())?.ok_or("No document supplied")?;
            Some(read_page(shown, &line)?)
        }
        None => None,
    };
    // Shown inside Zest's window: hidden until Zest says where.
    let embedded = !artifact
        && crate::browser_pane::EMBEDS
        && std::env::var_os(crate::browser_pane::EMBED_ENV).is_some();
    let event_loop = EventLoopBuilder::<Command>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_visible(!embedded)
        .with_decorations(!embedded)
        .with_title(
            document
                .as_ref()
                .map_or("Zest Browser", |page| page.title.as_str()),
        )
        .with_inner_size(LogicalSize::new(1080., 760.))
        .build(&event_loop)
        .map_err(|e| e.to_string())?;
    let mut context = WebContext::new(Some(
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join("web-data"),
    ));
    let mut webview = None;
    if let Some(doc) = document {
        if !cfg!(windows) {
            return Err(
                "Interactive HTML currently requires Windows. Source and Save HTML are available."
                    .into(),
            );
        }
        let routes = Arc::new(ArtifactRoutes::new(&doc)?);
        let source = routes.clone();
        let nav = routes.clone();
        let wrapper_url = routes.wrapper_url.clone();
        let served = Arc::new(AtomicBool::new(false));
        let seen = served.clone();
        let first_load = AtomicBool::new(true);
        let builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_custom_protocol("zest-artifact".into(), move |_, req| {
                let is_document = req.uri().path() == source.document_path;
                let response = source.response(req);
                if is_document && response.status().is_success() {
                    seen.store(true, Ordering::Release);
                }
                response
            })
            .with_navigation_handler(move |url| url == nav.wrapper_url || url == nav.document_url)
            .with_on_page_load_handler(move |event, url| {
                if matches!(event, wry::PageLoadEvent::Finished)
                    && url == wrapper_url
                    && first_load.swap(false, Ordering::AcqRel)
                {
                    if served.load(Ordering::Acquire) {
                        reply(Ok(json!({"ok":true})));
                    } else {
                        reply(Err("The isolated HTML frame failed to load".into()));
                    }
                }
            })
            .with_url(&routes.wrapper_url);
        webview = Some(build(builder, &window)?);
    }
    let proxy = event_loop.create_proxy();
    let input_proxy = proxy.clone();
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        while let Ok(Some(line)) = read_line(&mut input) {
            if artifact {
                break;
            }
            match read_command(&line) {
                Ok(command) => {
                    if input_proxy.send_event(command).is_err() {
                        break;
                    }
                }
                Err(e) => reply(Err(e)),
            }
        }
        let _ = input_proxy.send_event(Command::Close);
    });
    let mut epoch = 0u64;
    let mut opening = None;
    #[cfg_attr(not(windows), allow(unused_mut, unused_variables))]
    let mut parent: Option<isize> = None;
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            #[cfg_attr(not(windows), allow(unused_variables))]
            Event::UserEvent(Command::Place(place)) => {
                #[cfg(windows)]
                if embedded {
                    crate::browser_pane::apply(&window, place.as_ref(), &mut parent);
                }
            }
            Event::UserEvent(Command::Close)
            | Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *flow = ControlFlow::Exit,
            Event::UserEvent(Command::Loaded(id, url))
                if opening == Some(id) && external_url(&url) =>
            {
                opening = None;
                reply(Ok(json!({"ok":true,"action":"open","url":url})));
            }
            Event::UserEvent(Command::Browser(request)) => {
                if request.action == BrowserAction::Open {
                    let url = request.url.as_deref().unwrap_or_default();
                    if !external_url(url) {
                        reply(Err(
                            "Browser navigation requires an HTTP or HTTPS URL".into()
                        ));
                        return;
                    }
                    webview.take();
                    epoch += 1;
                    let id = epoch;
                    opening = Some(id);
                    let signal = proxy.clone();
                    let builder = WebViewBuilder::new_with_web_context(&mut context)
                        .with_url(url)
                        .with_navigation_handler(|url| external_url(&url))
                        .with_on_page_load_handler(move |event, url| {
                            if matches!(event, wry::PageLoadEvent::Finished) {
                                let _ = signal.send_event(Command::Loaded(id, url));
                            }
                        });
                    match build(builder, &window) {
                        Ok(view) => webview = Some(view),
                        Err(e) => {
                            opening = None;
                            reply(Err(e));
                        }
                    }
                    return;
                }
                let Some(view) = &webview else {
                    reply(Err("Open a browser page first".into()));
                    return;
                };
                let result = page_action(&request).and_then(|script| {
                    view.evaluate_script_with_callback(&script, |raw| {
                        reply(decode_eval_result(&raw))
                    })
                    .map_err(|e| e.to_string())
                });
                if let Err(e) = result {
                    reply(Err(e));
                }
            }
            _ => {}
        }
    })
}

#[cfg(test)]
mod command_tests {
    use super::*;

    #[test]
    fn a_placement_line_moves_the_window_and_a_request_acts() {
        let place = read_command(br#"{"place":{"host":7,"x":1,"y":2,"width":3,"height":4}}"#).unwrap();
        assert!(matches!(place, Command::Place(Some(p)) if p.host == 7 && p.width == 3));
        assert!(matches!(read_command(br#"{"place":null}"#).unwrap(), Command::Place(None)));
        let open = read_command(br#"{"action":"open","url":"https://example.com"}"#).unwrap();
        assert!(matches!(open, Command::Browser(request) if request.action == BrowserAction::Open));
        assert!(read_command(br#"{"place":"left"}"#).is_err());
    }
}

struct ArtifactRoutes {
    /// `/{token}/vendor/` when the page may load the bundled libraries.
    vendor_path: Option<String>,
    document_policy: String,
    wrapper_url: String,
    document_url: String,
    wrapper_path: String,
    document_path: String,
    wrapper: Vec<u8>,
    document: Vec<u8>,
    created: Instant,
}
impl ArtifactRoutes {
    fn new(page: &Page) -> Result<Self, String> {
        let mut random = [0u8; 32];
        getrandom::fill(&mut random).map_err(|e| e.to_string())?;
        let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let origin = if cfg!(windows) {
            "http://zest-artifact.localhost"
        } else {
            "zest-artifact://localhost"
        };
        let wrapper_path = format!("/{token}");
        let document_path = format!("{wrapper_path}/document");
        let wrapper_url = format!("{origin}{wrapper_path}");
        let document_url = format!("{origin}{document_path}");
        let vendor_path = page.libraries.then(|| format!("{wrapper_path}/vendor/"));
        let document_policy = match &vendor_path {
            Some(path) => visual::csp(&format!("{origin}{path}")),
            None => HTML_CSP.to_owned(),
        };
        let wrapper=format!(r#"<!doctype html><meta charset="utf-8"><title>Interactive document</title><style>body{{margin:0;height:100vh;display:flex;flex-direction:column;font:14px system-ui;background:#fff}}header{{padding:4px}}iframe{{border:0;flex:1}}</style><header><a href="{wrapper_url}">Reset document</a></header><iframe title="Interactive document" sandbox="allow-scripts" referrerpolicy="no-referrer" src="{document_url}"></iframe>"#).into_bytes();
        Ok(Self {
            vendor_path,
            document_policy,
            wrapper_url,
            document_url,
            wrapper_path,
            document_path,
            wrapper,
            document: page.html.clone().into_bytes(),
            created: Instant::now(),
        })
    }
    fn response(&self, request: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
        let uri = request.uri();
        let allowed = request.method() == "GET"
            && uri.query().is_none()
            && matches!(uri.host(), Some("localhost" | "zest-artifact.localhost"))
            && self.created.elapsed() < Duration::from_secs(1800);
        if let Some(file) = self.vendor_path.as_deref().and_then(|base| uri.path().strip_prefix(base)).filter(|_| allowed) {
            return library_response(file);
        }
        let (status, policy, body) = if allowed && uri.path() == self.wrapper_path {
            (
                200,
                format!(
                    "default-src 'none'; style-src 'unsafe-inline'; frame-src {}; base-uri 'none'; form-action 'none'",
                    self.document_url
                ),
                self.wrapper.clone(),
            )
        } else if allowed && uri.path() == self.document_path {
            (200, self.document_policy.clone(), self.document.clone())
        } else {
            (404, "default-src 'none'".into(), vec![])
        };
        Response::builder().status(status).header("Content-Type","text/html; charset=utf-8").header("Content-Security-Policy",policy)
            .header("Cache-Control","no-store").header("Referrer-Policy","no-referrer").header("X-Content-Type-Options","nosniff")
            .header("Permissions-Policy","camera=(), microphone=(), geolocation=(), payment=(), usb=(), clipboard-read=(), clipboard-write=()")
            .body(Cow::Owned(body)).expect("constant response headers")
    }
}

/// A bundled library file. Fonts load in CORS mode from the sandboxed (opaque-origin) frame,
/// so every library answer allows any origin; they are public, read-only and carry no data.
fn library_response(file: &str) -> Response<Cow<'static, [u8]>> {
    let builder = Response::builder()
        .header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Access-Control-Allow-Origin", "*")
        .header("Cross-Origin-Resource-Policy", "cross-origin");
    match visual::vendor_file(file) {
        Some((bytes, kind)) => builder.status(200).header("Content-Type", kind).body(Cow::Borrowed(bytes)),
        None => builder.status(404).header("Content-Type", "text/plain").body(Cow::Borrowed(&[][..])),
    }
    .expect("constant response headers")
}
