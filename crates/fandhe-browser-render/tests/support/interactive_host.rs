//! 操作モードの実ホストをループバックのサーバーにつなぐ、試験用の描画役（`PROF-7`・TASK-139・MS-11）。
//!
//! 本番の `HostRenderer` は操作モードでループバックを断るため、同じプロトコルでホストへ直接つなぐ。ホストの egress の
//! プロキシに試験用サーバーを渡すので、ホストの通信はそのサーバーにだけ届く。隔離（bwrap など）は無い。

use std::ffi::OsStr;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, PoisonError};

use fandhe_browser_core::interactive::{HostDomSnapshot, InteractivePageId};
use fandhe_browser_core::render::{
    ActAction, ActOutcome, ActRequest, BoundingBox, ElementRef, ElementVisibility,
    InteractivePageLoad, PageCookies, PageLoad, PageRef, RenderError, Renderer, Screenshot,
    ScreenshotOptions,
};
use fandhe_browser_render::codec;
use fandhe_browser_render::protocol::{
    ActExpect, ActParams, Action, LoadParams, MethodResult, PageInfo, Request, RequestId,
};

pub struct InteractiveHost(Mutex<Pipe>);

struct Pipe {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    id: u64,
}

impl InteractiveHost {
    /// `server_port` は、`CONNECT` にも答える試験用サーバーのポート。
    pub fn start(binary: &OsStr, server_port: u16) -> Self {
        let mut child = Command::new(binary)
            .args(["--stdio", "--interactive", "--egress-proxy-port"])
            .arg(server_port.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn host");
        let stdin = child.stdin.take().expect("stdin");
        let mut stdout = child.stdout.take().expect("stdout");
        codec::read_hello(&mut stdout).expect("hello");
        let id = 0;
        Self(Mutex::new(Pipe {
            child,
            stdin,
            stdout,
            id,
        }))
    }

    /// 1 往復する。試験ではホストのエラーが起きないことを前提にする。
    fn call(&self, request: &Request) -> MethodResult {
        let pipe = &mut *self.0.lock().expect("pipe");
        pipe.id += 1;
        let id = RequestId::new(pipe.id).expect("id");
        codec::write_request(&mut pipe.stdin, id, request).expect("write");
        let method = request.method();
        let limit = codec::response_frame_limit(method);
        let response = codec::read_response(&mut pipe.stdout, method, limit).expect("read");
        assert_eq!(response.id, id);
        response.outcome.expect("host error")
    }
}

impl Drop for InteractiveHost {
    fn drop(&mut self) {
        let pipe = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        let _ = pipe.child.kill();
        let _ = pipe.child.wait();
    }
}

fn page_id(page: &PageInfo) -> InteractivePageId {
    InteractivePageId::new(page.session(), page.doc_seq()).expect("page")
}

impl Renderer for InteractiveHost {
    fn capture_screenshot(&self, _: &ScreenshotOptions) -> Result<Screenshot, RenderError> {
        Err(RenderError::Unsupported)
    }

    fn element_visibility(&self, _: &ElementRef) -> Result<ElementVisibility, RenderError> {
        Err(RenderError::Unsupported)
    }

    fn bounding_box(&self, _: &ElementRef) -> Result<BoundingBox, RenderError> {
        Err(RenderError::Unsupported)
    }

    fn load_interactive(&self, page: &PageRef) -> Result<InteractivePageLoad, RenderError> {
        let params = LoadParams::new(page.url(), Some(20_000)).expect("params");
        let MethodResult::Load(load) = self.call(&Request::Load(params)) else {
            return Err(RenderError::ProtocolMismatch);
        };
        let page = page_id(load.page().expect("page"));
        Ok(InteractivePageLoad::new(
            PageLoad::new(load.final_url()),
            page,
        ))
    }

    fn dom_snapshot(&self) -> Result<HostDomSnapshot, RenderError> {
        let MethodResult::DomSnapshot(d) = self.call(&Request::DomSnapshot) else {
            return Err(RenderError::ProtocolMismatch);
        };
        let (page, html) = (page_id(d.page()), d.html().to_owned());
        HostDomSnapshot::new(page, d.url(), html, d.element_count(), d.snapshot())
            .map_err(|_| RenderError::ProtocolMismatch)
    }

    /// `fill` と `click` だけを送る。
    fn act(&self, r: &ActRequest) -> Result<ActOutcome, RenderError> {
        let action = match r.action() {
            ActAction::Click => Action::Click,
            ActAction::Fill { text, sensitive } => Action::fill(text, *sensitive).expect("fill"),
            _ => return Err(RenderError::InvalidParams),
        };
        let page = PageInfo::new(r.page().session(), r.page().doc_seq()).expect("page");
        let expect = ActExpect::new(r.tag()).expect("tag");
        let params = ActParams::new(page, r.snapshot(), r.node(), expect, action).expect("params");
        let MethodResult::Act(a) = self.call(&Request::Act(params)) else {
            return Err(RenderError::ProtocolMismatch);
        };
        Ok(ActOutcome::new(page_id(a.page()), a.navigated()))
    }

    fn page_cookies(&self) -> Result<PageCookies, RenderError> {
        let MethodResult::PageCookies(c) = self.call(&Request::PageCookies) else {
            return Err(RenderError::ProtocolMismatch);
        };
        let cookies = c.cookies().to_vec();
        Ok(PageCookies::new(page_id(c.page()), c.url(), cookies))
    }
}
