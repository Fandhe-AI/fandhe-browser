//! V8 / boa 共通のページスクリプトランナーのテストケース（TASK-109・Issue #780・#781・
//! ビヘイビア `JS-4` / `JS-6` / `JS-8`。タイマー・microtask は TASK-110・Issue #782・`JS-7`）。
//!
//! `tests/page_runner_v8.rs` と `tests/page_runner_boa.rs` が `#[path]` で取り込む。
//! 期待値は具体値で書く。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use std::sync::{Arc, Mutex};

use fandhe_browser_core::dom_bridge::TimerCallbackSource;
use fandhe_browser_core::fetch::{FetchOptions, Fetcher};
use fandhe_browser_core::{
    AbortKind, Config, EventLoopLimits, ExceptionKind, ExceptionMessageClass, LifecycleOutcome,
    NetRejectKind, NetRequestKind, PageNetLimits, PageRunInput, PageRunOptions, PageRunOutput,
    ScriptCollectionOptions, ScriptOutcome, SrcFetchErrorKind, USER_AGENT, WallTimeScope,
    run_page_scripts,
};

const BASE: &str = "https://example.test/";

fn run_page(engine: &str, html: &str, options: &PageRunOptions) -> PageRunOutput {
    let fetcher = Fetcher::new(FetchOptions::new()).expect("fetcher");
    run_page_at(engine, html, BASE, options, &fetcher)
}

/// 現スレッドの tokio ランタイム上で async のランナーを実行する（`Fetcher` は tokio 前提）。
fn run_page_at(
    engine: &str,
    html: &str,
    base: &str,
    options: &PageRunOptions,
    fetcher: &Fetcher,
) -> PageRunOutput {
    let cfg = Config::from_toml_str(&format!("[js]\nengine = \"{engine}\"\n")).expect("config");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(run_page_scripts(
        &PageRunInput::new(html, base),
        cfg.js(),
        options,
        fetcher,
    ))
    .expect("run")
}

/// `127.0.0.1` の空きポートで、どのパスにも `body` を返す最小サーバーを起動する。
fn spawn_script_server(body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut stream = stream;
                let mut buf = [0u8; 1024];
                let mut data = Vec::new();
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(buf.get(..n).unwrap_or(&[]));
                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    port
}

/// どのパスにも `status` と `body` を返す最小サーバー（非 2xx の検査用）。
fn spawn_status_server(status: &'static str, body: String) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let body = body.clone();
            std::thread::spawn(move || {
                let mut stream = stream;
                let mut buf = [0u8; 1024];
                let mut data = Vec::new();
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(buf.get(..n).unwrap_or(&[]));
                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    port
}

fn append(n: &str) -> String {
    format!(
        "<script>console.log('{n}');var p=document.createElement('p');p.textContent='{n}';\
         document.body.appendChild(p)</script>"
    )
}

/// `MutationObserver` の実 checkpoint での配信と上限打ち切り（#1138・`JS-7`・`JS-6`）。
fn mutation_observer_cases(engine: &str) {
    let page = |tag: &str, script: &str| {
        format!(
            "<body><script{tag}>function a(t){{var p=document.createElement('p');\
             p.textContent=t;document.body.appendChild(p)}}{script}</script></body>"
        )
    };
    let observe = "var mo=new MutationObserver(function(r){a('mo'+r.length)});\
                   mo.observe(document.getElementById('t')||document.body,{attributes:true});\
                   document.body.setAttribute('data-x','1');";

    eprintln!("case: JS-7 MutationObserver callback is delivered at the classic script checkpoint");
    let out = run_page(engine, &page("", observe), &PageRunOptions::default());
    assert_eq!(
        out.html().matches("<p>mo1</p>").count(),
        1,
        "{}",
        out.html()
    );
    assert!(out.abort().is_none(), "{:?}", out.abort());

    eprintln!("case: JS-7 MutationObserver callback is delivered after a module script");
    let out = run_page(engine, &page(" type=module", observe), &module_options());
    assert_eq!(
        out.html().matches("<p>mo1</p>").count(),
        1,
        "{}",
        out.html()
    );
    assert!(out.abort().is_none(), "{:?}", out.abort());

    // 上限（10000 件 / 1000 登録）を 1 件だけ超える回数で止め、遅い環境でも wall time より先に
    // 上限へ当たるよう、これらのケースだけ wall time を十分大きくして判定を決定的にする。
    let limit_opts = PageRunOptions::default()
        .with_script_wall_time(Duration::from_secs(60))
        .with_page_wall_time(Duration::from_secs(120));

    eprintln!("case: JS-6 pending mutation records are capped and abort the page");
    // op は 1 変更あたり 1 回のため、observer 100 個 × 変更 101 回で 10000 件を超える。
    let out = run_page(
        engine,
        &page(
            "",
            "for(var k=0;k<100;k++){new MutationObserver(function(){}).observe(document.body,{attributes:true})}\
             for(var i=0;i<101;i++){document.body.setAttribute('data-n',String(i))}",
        ),
        &limit_opts,
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::ResourceLimit)
    );
    assert!(out.bridge_diagnostics().mutation_observer_limit_exceeded);

    eprintln!("case: JS-6 mutation observer registrations are capped and abort the page");
    let out = run_page(
        engine,
        &page(
            "",
            "var el=document.createElement('i');\
             for(var i=0;i<1001;i++){new MutationObserver(function(){}).observe(el,{childList:true})}",
        ),
        &limit_opts,
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::ResourceLimit)
    );
    assert!(out.bridge_diagnostics().mutation_observer_limit_exceeded);
}

/// タイマー・microtask の共通ケース（`JS-7`・`JS-6`）。
fn timer_cases(engine: &str) {
    // 本文へ `<p>` を足すヘルパーを各ページの先頭に置く。
    let page = |script: &str| {
        format!(
            "<body><script>function a(t){{var p=document.createElement('p');\
             p.textContent=t;document.body.appendChild(p)}}{script}</script></body>"
        )
    };
    let opts = PageRunOptions::default();

    eprintln!("case: JS-7 timers fire in deadline order on a virtual clock");
    let out = run_page(
        engine,
        &page("setTimeout(function(){a('100')},100);setTimeout(function(){a('50')},50);"),
        &opts,
    );
    assert!(out.html().contains("<p>50</p><p>100</p>"), "{}", out.html());
    assert!(out.abort().is_none(), "{:?}", out.abort());
    assert_eq!(out.event_loop().fired(), 2);
    assert_eq!(
        out.event_loop().virtual_elapsed(),
        Duration::from_millis(100)
    );
    assert_eq!(out.event_loop().pending_at_end(), 0);

    eprintln!("case: JS-7 AbortSignal.timeout aborts with TimeoutError on the virtual clock");
    let out = run_page(
        engine,
        &page(
            "var s=AbortSignal.timeout(10);\
             s.addEventListener('abort',function(){a(s.reason.name+':'+s.reason.code)});\
             var bad='none';try{AbortSignal.timeout(-1)}catch(e){bad=e.name}a('neg:'+bad)",
        ),
        &opts,
    );
    assert!(
        out.html()
            .contains("<p>neg:TypeError</p><p>TimeoutError:23</p>"),
        "{}",
        out.html()
    );
    assert!(out.abort().is_none(), "{:?}", out.abort());
    assert_eq!(out.event_loop().fired(), 1);

    eprintln!("case: JS-7 a 29s timer does not wait in real time");
    let out = run_page(
        engine,
        &page("setTimeout(function(){a('late')},29000);"),
        &opts,
    );
    assert!(out.abort().is_none(), "{:?}", out.abort());
    assert!(out.html().contains("<p>late</p>"), "{}", out.html());
    assert_eq!(out.event_loop().virtual_elapsed(), Duration::from_secs(29));
    assert!(
        out.elapsed() < Duration::from_secs(5),
        "{:?}",
        out.elapsed()
    );

    eprintln!("case: JS-7 microtask runs before the timer of the same task");
    let out = run_page(
        engine,
        &page("setTimeout(function(){a('t')},0);queueMicrotask(function(){a('m')});a('s');"),
        &opts,
    );
    assert!(
        out.html().contains("<p>s</p><p>m</p><p>t</p>"),
        "{}",
        out.html()
    );

    eprintln!("case: JS-7 clearTimeout / clearInterval cancel timers");
    let out = run_page(
        engine,
        &page(
            "var x=setTimeout(function(){a('x')},10);clearTimeout(x);\
             setTimeout(function(){a('y')},20);\
             var n=0;var i=setInterval(function(){n++;a('i'+n);if(n==3){clearInterval(i)}},5);",
        ),
        &opts,
    );
    assert!(!out.html().contains("<p>x</p>"), "{}", out.html());
    assert!(
        out.html().contains("<p>i1</p><p>i2</p><p>i3</p><p>y</p>"),
        "{}",
        out.html()
    );
    assert!(!out.html().contains("<p>i4</p>"), "{}", out.html());
    assert_eq!(out.event_loop().fired(), 4);
    assert!(out.abort().is_none(), "{:?}", out.abort());

    eprintln!("case: JS-6 runaway setInterval(0) and recursive setTimeout are bounded");
    let small = PageRunOptions::default()
        .with_event_loop_limits(EventLoopLimits::default().with_max_timer_fires(50));
    let out = run_page(
        engine,
        &page(
            "var n=0;setInterval(function(){n++;document.body.setAttribute('data-n',String(n))},0);",
        ),
        &small,
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::TimerFires { limit: 50 })
    );
    assert!(out.html().contains("data-n=\"50\""), "{}", out.html());
    let out = run_page(
        engine,
        &page(
            "var n=0;function r(){n++;document.body.setAttribute('data-n',String(n));\
             setTimeout(r,0)}r();",
        ),
        &small,
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::TimerFires { limit: 50 })
    );
    assert!(out.html().contains("data-n=\"51\""), "{}", out.html());

    eprintln!("case: JS-6 registered timers limit aborts the page");
    let few = PageRunOptions::default()
        .with_event_loop_limits(EventLoopLimits::default().with_max_registered_timers(5));
    let out = run_page(
        engine,
        &page("for(var i=0;i<6;i++){setTimeout(function(){a('z')},1000)}"),
        &few,
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::RegisteredTimers { limit: 5 })
    );
    assert_eq!(out.event_loop().fired(), 0);

    eprintln!("case: JS-6 direct timerClear loop keeps registration and sweeps shim retention");
    // 1000 回の登録・取り消しは CI の実測で 0.45〜1.0 秒、遅いランナーでは 3.3 秒かかり、既定の
    // script wall time（2 秒）に先に当たった（#1677）。判定を件数だけで決めるため、このケースだけ
    // script / page wall time を十分大きくする（ミューテーション記録・microtask の件数上限の
    // ケースと同じ形）。
    let few_slow = PageRunOptions::default()
        .with_event_loop_limits(EventLoopLimits::default().with_max_registered_timers(5))
        .with_script_wall_time(Duration::from_secs(60))
        .with_page_wall_time(Duration::from_secs(120));
    let out = run_page(
        engine,
        &page(
            "for(var i=0;i<1000;i++){var id=setTimeout(function(){a('x')},100);\
             __dom.op('timerClear',id)}\
             setTimeout(function(){a('ok')},1);",
        ),
        &few_slow,
    );
    assert_eq!(out.abort().map(|a| a.kind().clone()), None);
    assert_eq!(out.event_loop().fired(), 1);
    assert!(out.html().contains("ok"), "{}", out.html());

    eprintln!("case: JS-6 op budget exhausted before a timer fires aborts with ResourceLimit");
    let tight = PageRunOptions::default().with_bridge_limits(
        fandhe_browser_core::DomBridgeLimits::default().with_max_ops_per_page(6),
    );
    let out = run_page(
        engine,
        &page(
            "setTimeout(function(){a('late')},1);for(var k=0;k<20;k++){try{document.body}catch(e){}}",
        ),
        &tight,
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::ResourceLimit)
    );
    assert!(!out.html().contains("<p>late</p>"), "{}", out.html());

    eprintln!("case: JS-6 op budget exhausted inside a microtask aborts with ResourceLimit");
    let out = run_page(
        engine,
        &page("queueMicrotask(function(){for(var k=0;k<20;k++){try{document.body}catch(e){}}});"),
        &tight,
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::ResourceLimit)
    );

    eprintln!("case: JS-7 untrusted delays are normalized");
    let out = run_page(
        engine,
        &page(
            "setTimeout(function(){a('neg')},-5);setTimeout(function(){a('nan')},NaN);\
             setTimeout(function(){a('str')},'abc');setTimeout(function(){a('inf')},Infinity);",
        ),
        &opts,
    );
    assert!(
        out.html().contains("<p>neg</p><p>nan</p><p>str</p>"),
        "{}",
        out.html()
    );
    assert!(!out.html().contains("<p>inf</p>"), "{}", out.html());
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::VirtualTime {
            limit: Duration::from_secs(30)
        })
    );
    assert_eq!(out.event_loop().fired(), 3);

    eprintln!("case: JS-7 callback exceptions are aggregated and later timers continue");
    let out = run_page(
        engine,
        &page(
            "setTimeout(function(){a('1')},1);setTimeout(function(){throw new Error('boom')},2);\
             setTimeout(function(){a('3')},3);",
        ),
        &opts,
    );
    assert!(out.html().contains("<p>1</p><p>3</p>"), "{}", out.html());
    let errors = &out.bridge_diagnostics().timer_errors;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].source, TimerCallbackSource::Timeout);
    assert_eq!(errors[0].message, "boom");
    assert_eq!(errors[0].summary.kind(), ExceptionKind::Error);
    assert_eq!(
        errors[0].summary.message_class(),
        ExceptionMessageClass::Other
    );
    assert!(out.abort().is_none(), "{:?}", out.abort());

    eprintln!("case: JS-7 timer exceptions carry kind/class/identifier summaries (#1156)");
    let out = run_page(
        engine,
        &page(
            "setTimeout(function(){undefinedFn()},1);\
             setTimeout(function(){throw new TypeError('x')},2);",
        ),
        &opts,
    );
    let errors = &out.bridge_diagnostics().timer_errors;
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert_eq!(errors[0].summary.kind(), ExceptionKind::ReferenceError);
    assert_eq!(
        errors[0].summary.message_class(),
        ExceptionMessageClass::NotDefined
    );
    assert_eq!(errors[0].summary.identifier(), Some("undefinedFn"));
    assert_eq!(errors[1].summary.kind(), ExceptionKind::TypeError);
    assert_eq!(
        errors[1].summary.message_class(),
        ExceptionMessageClass::Other
    );

    eprintln!("case: JS-7 instanceof rhs errors are classified and stack is opt-in (#1168)");
    let instanceof_page = page("setTimeout(function(){ var x = {}; x instanceof undefined },1);");
    let out = run_page(engine, &instanceof_page, &opts);
    let errors = &out.bridge_diagnostics().timer_errors;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].summary.kind(), ExceptionKind::TypeError);
    assert_eq!(
        errors[0].summary.message_class(),
        ExceptionMessageClass::InstanceofNotObject
    );
    assert_eq!(errors[0].raw_stack(), None);
    let retain = opts.clone().with_retain_raw_exception_messages(true);
    let out = run_page(engine, &instanceof_page, &retain);
    let errors = &out.bridge_diagnostics().timer_errors;
    assert_eq!(errors.len(), 1, "{errors:?}");
    // stack の形式はエンジン依存（boa は非標準）。V8 では取得できることだけ確認する。
    let stack = errors[0].raw_stack();
    assert!(stack.is_none_or(|s| s.len() <= 1024), "{stack:?}");

    eprintln!("case: JS-5 console.error Error stack is opt-in and bounded (#1183)");
    let console_page = page(
        "function pageThrower(){ try { null.registered } catch (e) { console.error('%s', e); \
         console.log(e); } } pageThrower();",
    );
    let out = run_page(engine, &console_page, &opts);
    let msgs = &out.bridge_diagnostics().console_messages;
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    assert!(msgs.iter().all(|m| m.raw_stack().is_none()), "{msgs:?}");
    let retain = opts.clone().with_retain_raw_exception_messages(true);
    let out = run_page(engine, &console_page, &retain);
    let msgs = &out.bridge_diagnostics().console_messages;
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    // stack の形式はエンジン依存（boa は非標準）。上限だけ確認し、log レベルは拾わない。
    let stack = msgs[0].raw_stack();
    assert!(stack.is_none_or(|s| s.len() <= 1024), "{stack:?}");
    assert_eq!(msgs[1].raw_stack(), None);
    if let Some(s) = stack.filter(|s| s.contains("    at ")) {
        assert!(s.contains("pageThrower"), "{s}");
    }

    eprintln!("case: JS-7 pending timers report delay, due time and repeat (Issue #1176)");
    let out = run_page(engine, &page("setTimeout(function(){},60000);"), &opts);
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::VirtualTime {
            limit: Duration::from_secs(30)
        })
    );
    let pending = out.event_loop().pending_timers();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].delay(), Duration::from_secs(60));
    assert_eq!(pending[0].due_at(), Duration::from_secs(60));
    assert!(!pending[0].repeat());
    // opt-in が無いときは登録元を保持しない。
    assert_eq!(pending[0].raw_origin(), None);
    let out = run_page(engine, &page("setInterval(function(){},40000);"), &opts);
    let pending = out.event_loop().pending_timers();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert_eq!(pending[0].delay(), Duration::from_secs(40));
    assert!(pending[0].repeat());

    eprintln!("case: JS-6 pending timer origin is captured only with the opt-in (Issue #1176)");
    let retain = opts.clone().with_retain_raw_exception_messages(true);
    let out = run_page(engine, &page("setTimeout(function(){},60000);"), &retain);
    let pending = out.event_loop().pending_timers();
    assert_eq!(pending.len(), 1, "{pending:?}");
    // stack の形式はエンジン依存（boa は非標準で None もあり得る。REPAIR-3）。上限だけ確認する。
    let origin = pending[0].raw_origin();
    assert!(origin.is_none_or(|s| s.len() <= 1024), "{origin:?}");
    // Debug には本文を出さない。
    assert!(!format!("{:?}", pending[0]).contains("setTimeout"));
    // V8 形式では shim 自身のフレームを除き、先頭がページ側の呼び出し位置になる。
    let out = run_page(
        engine,
        &page("function pageCaller(){setTimeout(function(){},60000);}pageCaller();"),
        &retain,
    );
    let pending = out.event_loop().pending_timers();
    assert_eq!(pending.len(), 1, "{pending:?}");
    if let Some(origin) = pending[0].raw_origin().filter(|s| s.contains("    at ")) {
        let first = origin.lines().next().unwrap_or_default();
        assert!(first.contains("pageCaller"), "{origin:?}");
        for shim in ["noteOrigin", "schedule", "setTimeout"] {
            assert!(!origin.contains(shim), "{shim}: {origin:?}");
        }
    }

    eprintln!("case: JS-6 page cannot invoke the timer dispatcher directly to bypass limits");
    let out = run_page(
        engine,
        &page(
            "var n=0;var id=setInterval(function(){n++},40000);\
             for(var i=0;i<2000;i++){__fandheRunTimer(id)}a('n'+n);",
        ),
        &opts,
    );
    assert!(out.html().contains("<p>n0</p>"), "{}", out.html());
    assert_eq!(out.event_loop().fired(), 0);

    eprintln!("case: JS-6 pending microtasks are capped and abort the page");
    // 上限（10000）を 1 件だけ超える回数で止め、遅い環境でも wall time より先に件数上限へ
    // 当たるよう、このケースだけ script / page wall time を十分大きくして判定を決定的にする。
    let microtask_opts = PageRunOptions::default()
        .with_script_wall_time(Duration::from_secs(60))
        .with_page_wall_time(Duration::from_secs(120));
    let out = run_page(
        engine,
        &page("for(var i=0;i<10001;i++){queueMicrotask(function(){})}"),
        &microtask_opts,
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::ResourceLimit)
    );

    eprintln!("case: JS-7 string handlers are not evaluated");
    let out = run_page(
        engine,
        &page("setTimeout(\"document.body.setAttribute('data-x','1')\",0);"),
        &opts,
    );
    assert!(!out.html().contains("data-x=\"1\""), "{}", out.html());
    assert_eq!(out.bridge_diagnostics().timer_string_handlers_ignored, 1);
    assert!(out.abort().is_none(), "{:?}", out.abort());

    eprintln!(
        "case: JS-7 extra arguments, TypeError for non-function microtask, locked dispatcher"
    );
    let out = run_page(
        engine,
        &page(
            "setTimeout(function(x,y){a(x+y)},0,'a','b');\
             try{queueMicrotask(1)}catch(e){a(e.name)}\
             try{Object.defineProperty(globalThis,'__fandheRunTimer',{value:1})}catch(e){a('locked')}",
        ),
        &opts,
    );
    assert!(
        out.html()
            .contains("<p>TypeError</p><p>locked</p><p>ab</p>"),
        "{}",
        out.html()
    );
}

/// 直下の子プロセス数（Linux のみ。`/proc/*/stat` の ppid を走査する）。
#[cfg(target_os = "linux")]
fn child_process_count() -> usize {
    let me = std::process::id();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return 0;
    };
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().parse::<u32>().is_ok())
        .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
        .filter(|stat| {
            // 形式: pid (comm) state ppid ...。comm は括弧を含み得るので最後の ')' 以降を読む。
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<u32>().ok())
                == Some(me)
        })
        .count()
}

/// 全ケースを `engine`（`"v8"` / `"boa"`）で実行する。
/// 受信した要求の先頭行とヘッダを記録する最小サーバー（到達回数・ヘッダの検査用）。
/// `respond` はパスから `(status 行, 追加ヘッダ, 本文)` を返す。
type Hits = Arc<Mutex<Vec<String>>>;

fn spawn_recording_server(
    respond: impl Fn(&str) -> (&'static str, String, String) + Send + Sync + 'static,
) -> (u16, Hits) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let hits: Hits = Arc::new(Mutex::new(Vec::new()));
    let respond = Arc::new(respond);
    let recorded = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (respond, recorded) = (respond.clone(), recorded.clone());
            std::thread::spawn(move || {
                let mut stream = stream;
                let mut buf = [0u8; 1024];
                let mut data = Vec::new();
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(buf.get(..n).unwrap_or(&[]));
                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&data).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                if let Ok(mut r) = recorded.lock() {
                    r.push(head);
                }
                let (status, extra, body) = respond(&path);
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    (port, hits)
}

fn hit_count(hits: &Hits) -> usize {
    hits.lock().map(|h| h.len()).unwrap_or(usize::MAX)
}

fn loopback_fetcher() -> Fetcher {
    Fetcher::new(FetchOptions::new().with_allow_private_network_access(true)).expect("fetcher")
}

fn rejections(out: &PageRunOutput) -> Vec<(NetRequestKind, NetRejectKind)> {
    out.bridge_diagnostics()
        .net_rejections
        .iter()
        .map(|r| (r.request, r.kind))
        .collect()
}

/// XHR の本文を `<p>` として DOM に書くページ（`onload` と `onerror` で別の目印を出す）。
fn xhr_page(url: &str) -> String {
    format!(
        "<body><script>function a(t){{var p=document.createElement('p');p.textContent=t;\
         document.body.appendChild(p)}}\
         var x=new XMLHttpRequest();x.open('GET','{url}');\
         x.onload=function(){{a('load:'+x.status+':'+x.responseText)}};\
         x.onerror=function(){{a('error:'+x.status)}};x.send();</script></body>"
    )
}

/// ページ内 `XMLHttpRequest` の共通ケース（両エンジン。`JS-8`・`JS-6`・`SEC-2`）。
fn net_cases(engine: &str) {
    let opts = PageRunOptions::default();

    eprintln!("case: JS-8 XHR GET resolves against the page URL and sees status + body");
    let (port, hits) = spawn_recording_server(|path| match path {
        "/dir/data.txt" => ("200 OK", String::new(), "hello".to_string()),
        _ => ("404 Not Found", String::new(), "nope".to_string()),
    });
    let base = format!("http://127.0.0.1:{port}/dir/page.html");
    let out = run_page_at(
        engine,
        &xhr_page("data.txt"),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert!(
        out.html().contains("<p>load:200:hello</p>"),
        "{}",
        out.html()
    );
    assert!(out.abort().is_none(), "{:?}", out.abort());
    assert_eq!(hit_count(&hits), 1);
    assert_eq!(out.net().started(), 1);
    assert_eq!(out.net().completed(), 1);
    assert_eq!(out.net().response_bytes(), 5);
    assert_eq!(out.net().pending_at_end(), 0);
    assert!(rejections(&out).is_empty());

    eprintln!("case: JS-8 XHR callback exceptions are classified and stack is opt-in (#1172)");
    let throwing = "<body><script>\
        var x=new XMLHttpRequest();x.open('GET','data.txt');\
        x.onload=function(){ undefinedFn(); };x.send();\
        </script></body>";
    // 既存ケースの件数検証（hit_count）に影響させないよう、専用のサーバーを使う。
    let (cb_port, _cb_hits) =
        spawn_recording_server(|_| ("200 OK", String::new(), "hello".to_string()));
    let cb_base = format!("http://127.0.0.1:{cb_port}/dir/page.html");
    let out = run_page_at(engine, throwing, &cb_base, &opts, &loopback_fetcher());
    let errs = &out.bridge_diagnostics().net_callback_errors;
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].request, NetRequestKind::Xhr);
    assert_eq!(errs[0].summary.kind(), ExceptionKind::ReferenceError);
    assert_eq!(
        errs[0].summary.message_class(),
        ExceptionMessageClass::NotDefined
    );
    assert_eq!(errs[0].summary.identifier(), Some("undefinedFn"));
    assert_eq!(errs[0].raw_stack(), None);
    let retain = opts.clone().with_retain_raw_exception_messages(true);
    let out = run_page_at(engine, throwing, &cb_base, &retain, &loopback_fetcher());
    let errs = &out.bridge_diagnostics().net_callback_errors;
    assert_eq!(errs.len(), 1, "{errs:?}");
    let stack = errs[0].raw_stack();
    assert!(stack.is_none_or(|s| s.len() <= 1024), "{stack:?}");

    eprintln!("case: JS-8 a fire-and-forget fetch is accepted and delivered on both engines");
    let out = run_page_at(
        engine,
        "<body><script>fetch('data.txt')</script></body>",
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert_eq!(hit_count(&hits), 2);
    assert_eq!(out.net().started(), 1);
    assert_eq!(out.net().completed(), 1);
    assert_eq!(out.net().response_bytes(), 5);

    eprintln!("case: JS-8 XHR sends no Cookie / Authorization and keeps the honest User-Agent");
    {
        let recorded = hits.lock().expect("hits");
        let head = recorded.first().expect("one request").to_ascii_lowercase();
        assert!(head.starts_with("get /dir/data.txt "), "{head}");
        assert!(!head.contains("cookie:"), "{head}");
        assert!(!head.contains("authorization:"), "{head}");
        assert!(
            head.contains(&format!("user-agent: {}", USER_AGENT.to_ascii_lowercase())),
            "{head}"
        );
    }

    eprintln!("case: JS-8 XHR calls onload with status 404 for an HTTP error");
    let out = run_page_at(
        engine,
        &xhr_page("missing.txt"),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert!(
        out.html().contains("<p>load:404:nope</p>"),
        "{}",
        out.html()
    );

    eprintln!("case: JS-8 XHR rejects non-GET, request bodies and synchronous mode");
    let (port, hits) = spawn_recording_server(|_| ("200 OK", String::new(), "x".to_string()));
    let base = format!("http://127.0.0.1:{port}/page.html");
    let html = "<body><script>function a(t){var p=document.createElement('p');p.textContent=t;\
        document.body.appendChild(p)}\
        var x=new XMLHttpRequest();x.open('POST','a');x.onerror=function(){a('e1')};x.send();\
        var y=new XMLHttpRequest();y.open('GET','a');y.onerror=function(){a('e2')};y.send('body');\
        var z=new XMLHttpRequest();try{z.open('GET','a',false)}catch(e){a('sync-throws')}\
        </script></body>";
    let out = run_page_at(engine, html, &base, &opts, &loopback_fetcher());
    assert!(
        out.html().contains("<p>sync-throws</p><p>e1</p><p>e2</p>"),
        "{}",
        out.html()
    );
    assert_eq!(
        rejections(&out),
        vec![
            (NetRequestKind::Xhr, NetRejectKind::UnsupportedMethod),
            (NetRequestKind::Xhr, NetRejectKind::RequestBody),
            (NetRequestKind::Xhr, NetRejectKind::SyncXhr),
        ]
    );
    assert_eq!(hit_count(&hits), 0);
    assert_eq!(out.net().started(), 0);

    eprintln!(
        "case: JS-8 cross-origin and unsafe targets are refused without touching the network"
    );
    let (port, hits) = spawn_recording_server(|_| ("200 OK", String::new(), "secret".to_string()));
    let fetcher = Fetcher::new(FetchOptions::new()).expect("fetcher");
    let targets = [
        (
            format!("http://127.0.0.1:{port}/x?secret=1"),
            NetRejectKind::CrossOrigin,
        ),
        ("http://10.0.0.1/".to_string(), NetRejectKind::CrossOrigin),
        ("http://[::1]/".to_string(), NetRejectKind::CrossOrigin),
        (
            "http://169.254.169.254/latest".to_string(),
            NetRejectKind::CrossOrigin,
        ),
        ("file:///etc/passwd".to_string(), NetRejectKind::InvalidUrl),
        ("ftp://example.test/".to_string(), NetRejectKind::InvalidUrl),
    ];
    for (url, want) in targets {
        let out = run_page_at(
            engine,
            &xhr_page(&url),
            "https://example.test/",
            &opts,
            &fetcher,
        );
        assert!(
            out.html().contains("<p>error:0</p>"),
            "{url}: {}",
            out.html()
        );
        assert_eq!(rejections(&out), vec![(NetRequestKind::Xhr, want)], "{url}");
        // 診断に URL・クエリ・パスを残さない。
        let dump = format!("{:?}", out.bridge_diagnostics());
        for banned in ["127.0.0.1", "secret", "passwd", "169.254"] {
            assert!(!dump.contains(banned), "{banned} in {dump}");
        }
    }
    assert_eq!(hit_count(&hits), 0);

    eprintln!("case: JS-8 SSRF: a same-origin internal address is refused by the Fetcher");
    let out = run_page_at(
        engine,
        &xhr_page("/x"),
        &format!("http://127.0.0.1:{port}/page.html"),
        &opts,
        &fetcher,
    );
    assert!(out.html().contains("<p>error:0</p>"), "{}", out.html());
    assert_eq!(
        rejections(&out),
        vec![(NetRequestKind::Xhr, NetRejectKind::DisallowedAddress)]
    );
    assert_eq!(hit_count(&hits), 0);

    eprintln!("case: JS-8 a cross-origin redirect response is not exposed to the page");
    let (other_port, other_hits) =
        spawn_recording_server(|_| ("200 OK", String::new(), "leaked".to_string()));
    let (port, _hits) = spawn_recording_server(move |_| {
        (
            "302 Found",
            format!("Location: http://localhost:{other_port}/secret\r\n"),
            String::new(),
        )
    });
    let out = run_page_at(
        engine,
        &xhr_page("r"),
        &format!("http://127.0.0.1:{port}/page.html"),
        &opts,
        &loopback_fetcher(),
    );
    assert!(out.html().contains("<p>error:0</p>"), "{}", out.html());
    assert!(!out.html().contains("leaked"), "{}", out.html());
    assert_eq!(
        rejections(&out),
        vec![(NetRequestKind::Xhr, NetRejectKind::CrossOrigin)]
    );
    // 別オリジンには要求自体が出ない（応答を隠すだけでなく送信前に打ち切る）。
    assert_eq!(hit_count(&other_hits), 0);

    eprintln!("case: JS-8 an A -> B -> A redirect chain never sends a request to B");
    let a_port_cell = Arc::new(std::sync::atomic::AtomicU16::new(0));
    let b_cell = a_port_cell.clone();
    let (b_port, b_hits) = spawn_recording_server(move |_| {
        let a = b_cell.load(std::sync::atomic::Ordering::SeqCst);
        (
            "302 Found",
            format!("Location: http://127.0.0.1:{a}/final\r\n"),
            String::new(),
        )
    });
    let (a_port, a_hits) = spawn_recording_server(move |path| match path {
        "/final" => ("200 OK", String::new(), "leaked".to_string()),
        _ => (
            "302 Found",
            format!("Location: http://localhost:{b_port}/mid\r\n"),
            String::new(),
        ),
    });
    a_port_cell.store(a_port, std::sync::atomic::Ordering::SeqCst);
    let out = run_page_at(
        engine,
        &xhr_page("r"),
        &format!("http://127.0.0.1:{a_port}/page.html"),
        &opts,
        &loopback_fetcher(),
    );
    assert!(out.html().contains("<p>error:0</p>"), "{}", out.html());
    assert!(!out.html().contains("leaked"), "{}", out.html());
    assert_eq!(
        rejections(&out),
        vec![(NetRequestKind::Xhr, NetRejectKind::CrossOrigin)]
    );
    assert_eq!(hit_count(&b_hits), 0);
    assert_eq!(hit_count(&a_hits), 1);

    eprintln!("case: JS-8 re-opening an XHR drops the stale response");
    let (port, _hits) = spawn_recording_server(|path| match path {
        "/old" => ("200 OK", String::new(), "OLD".to_string()),
        _ => ("200 OK", String::new(), "NEW".to_string()),
    });
    let html = "<body><script>function a(t){var p=document.createElement('p');p.textContent=t;\
        document.body.appendChild(p)}\
        var x=new XMLHttpRequest();x.onload=function(){a('load:'+x.responseText)};\
        x.open('GET','old');x.send();x.open('GET','new');x.send();</script></body>";
    let out = run_page_at(
        engine,
        html,
        &format!("http://127.0.0.1:{port}/page.html"),
        &opts,
        &loopback_fetcher(),
    );
    assert!(
        out.html().contains("<p>load:NEW</p>") && !out.html().contains("OLD"),
        "{}",
        out.html()
    );
    assert_eq!(out.html().matches("<p>load:").count(), 1, "{}", out.html());

    eprintln!("case: JS-8 dangerous redirects are refused by the Fetcher");
    let (port, hits) = spawn_recording_server(|path| match path {
        "/to-file" => (
            "302 Found",
            "Location: file:///etc/passwd\r\n".to_string(),
            String::new(),
        ),
        _ => (
            "302 Found",
            "Location: ftp://example.test/x\r\n".to_string(),
            String::new(),
        ),
    });
    let base = format!("http://127.0.0.1:{port}/page.html");
    for path in ["to-file", "to-ftp"] {
        let out = run_page_at(engine, &xhr_page(path), &base, &opts, &loopback_fetcher());
        assert!(
            out.html().contains("<p>error:0</p>"),
            "{path}: {}",
            out.html()
        );
        assert_eq!(
            rejections(&out),
            vec![(NetRequestKind::Xhr, NetRejectKind::DisallowedScheme)],
            "{path}"
        );
    }
    assert_eq!(hit_count(&hits), 2);

    eprintln!(
        "case: JS-8 abort() / re-open() drop an unsent request before it reaches the network"
    );
    let (port, hits) = spawn_recording_server(|path| match path {
        "/kept" => ("200 OK", String::new(), "kept".to_string()),
        _ => ("200 OK", String::new(), "stale".to_string()),
    });
    let base = format!("http://127.0.0.1:{port}/page.html");
    let html = "<body><script>function a(t){var p=document.createElement('p');p.textContent=t;\
        document.body.appendChild(p)}\
        var x=new XMLHttpRequest();x.onload=function(){a('x:'+x.responseText)};\
        x.open('GET','aborted');x.send();x.abort();\
        var y=new XMLHttpRequest();y.onload=function(){a('y:'+y.responseText)};\
        y.open('GET','reopened-old');y.send();y.open('GET','kept');y.send();</script></body>";
    let out = run_page_at(engine, html, &base, &opts, &loopback_fetcher());
    assert!(out.html().contains("<p>y:kept</p>"), "{}", out.html());
    assert!(!out.html().contains("<p>y:stale"), "{}", out.html());
    assert!(!out.html().contains("<p>x:"), "{}", out.html());
    assert_eq!(hit_count(&hits), 1);
    // 受理数は中止しても戻さない（要求数上限の迂回防止）。ネットへ出たのは 1 件だけ。
    assert_eq!(out.net().started(), 3);
    assert_eq!(out.net().cancelled(), 2);
    assert_eq!(out.net().pending_at_end(), 0);

    eprintln!("case: JS-6 request count: the Nth request is accepted, the N+1th rejected");
    let (port, hits) = spawn_recording_server(|_| ("200 OK", String::new(), "ok".to_string()));
    let base = format!("http://127.0.0.1:{port}/page.html");
    let html = "<body><script>function a(t){var p=document.createElement('p');p.textContent=t;\
        document.body.appendChild(p)}\
        for(var i=0;i<3;i++){(function(n){var x=new XMLHttpRequest();x.open('GET','r'+n);\
        x.onload=function(){a('ok'+n)};x.onerror=function(){a('err'+n)};x.send()})(i)}\
        </script></body>";
    let limited =
        PageRunOptions::default().with_net_limits(PageNetLimits::default().with_max_requests(2));
    let out = run_page_at(engine, html, &base, &limited, &loopback_fetcher());
    assert!(out.html().contains("<p>err2</p>"), "{}", out.html());
    assert!(
        out.html().contains("<p>ok0</p><p>ok1</p>"),
        "{}",
        out.html()
    );
    assert_eq!(
        rejections(&out),
        vec![(NetRequestKind::Xhr, NetRejectKind::RequestLimit)]
    );
    assert_eq!(hit_count(&hits), 2);
    assert_eq!(out.net().started(), 2);
    assert_eq!(PageNetLimits::default().max_requests(), 50);

    eprintln!(
        "case: JS-6 cumulative bytes: exactly the limit is accepted, then requests are rejected"
    );
    let (port, hits) =
        spawn_recording_server(|_| ("200 OK", String::new(), "0123456789".to_string()));
    let base = format!("http://127.0.0.1:{port}/page.html");
    let limited = PageRunOptions::default()
        .with_net_limits(PageNetLimits::default().with_max_response_bytes(10));
    let html = "<body><script>function a(t){var p=document.createElement('p');p.textContent=t;\
        document.body.appendChild(p)}\
        for(var i=0;i<2;i++){(function(n){var x=new XMLHttpRequest();x.open('GET','r'+n);\
        x.onload=function(){a('ok'+n)};x.onerror=function(){a('err'+n)};x.send()})(i)}\
        </script></body>";
    let out = run_page_at(engine, html, &base, &limited, &loopback_fetcher());
    assert!(
        out.html().contains("<p>ok0</p><p>err1</p>"),
        "{}",
        out.html()
    );
    assert_eq!(out.net().response_bytes(), 10);
    assert!(out.bridge_diagnostics().net_limit_exceeded);
    assert_eq!(
        rejections(&out),
        vec![(NetRequestKind::Xhr, NetRejectKind::ResponseBytesLimit)]
    );
    // 2 件目は上限到達後なのでネットワークへ出ない。
    assert_eq!(hit_count(&hits), 1);

    eprintln!("case: JS-6 a response over the remaining bytes is rejected");
    let limited = PageRunOptions::default()
        .with_net_limits(PageNetLimits::default().with_max_response_bytes(9));
    let out = run_page_at(engine, &xhr_page("r"), &base, &limited, &loopback_fetcher());
    assert!(out.html().contains("<p>error:0</p>"), "{}", out.html());
    assert_eq!(
        rejections(&out),
        vec![(NetRequestKind::Xhr, NetRejectKind::ResponseBytesLimit)]
    );
    assert_eq!(out.net().response_bytes(), 0);

    eprintln!("case: JS-6 an over-limit non-2xx body is rejected, not delivered as empty success");
    let (port, _hits) =
        spawn_recording_server(|_| ("404 Not Found", String::new(), "0123456789".to_string()));
    let base = format!("http://127.0.0.1:{port}/page.html");
    let out = run_page_at(engine, &xhr_page("r"), &base, &limited, &loopback_fetcher());
    assert!(out.html().contains("<p>error:0</p>"), "{}", out.html());
    assert!(out.bridge_diagnostics().net_limit_exceeded);
    assert_eq!(
        rejections(&out),
        vec![(NetRequestKind::Xhr, NetRejectKind::ResponseBytesLimit)]
    );

    eprintln!("case: JS-6 a stalled response is cut off by the page wall time");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    });
    let base = format!("http://127.0.0.1:{port}/page.html");
    let timed = PageRunOptions::default().with_page_wall_time(Duration::from_millis(300));
    let started = std::time::Instant::now();
    let out = run_page_at(engine, &xhr_page("r"), &base, &timed, &loopback_fetcher());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert!(
        matches!(
            out.abort().map(|a| a.kind()),
            Some(AbortKind::WallTime { .. })
        ),
        "{:?}",
        out.abort()
    );
}

/// ページ内 `fetch`（ネイティブ Promise）のケース。
///
/// boa は `evaluate_script` の後に Promise ジョブを drain しないため `.then` の続きが走らない
/// （js crate の制約。TASK-30）。そのため V8 のテストだけが呼ぶ。
#[allow(dead_code)]
pub fn run_fetch_promises(engine: &str) {
    let opts = PageRunOptions::default();
    let (port, hits) = spawn_recording_server(|path| match path {
        "/dir/data.json" => (
            "200 OK",
            String::new(),
            "{\"name\":\"fandhe\",\"n\":3}".to_string(),
        ),
        "/dir/bad.json" => ("200 OK", String::new(), "{oops".to_string()),
        _ => ("404 Not Found", String::new(), "nope".to_string()),
    });
    let base = format!("http://127.0.0.1:{port}/dir/page.html");
    let helper = "function a(t){var p=document.createElement('p');p.textContent=t;\
        document.body.appendChild(p)}";
    let page = |script: &str| format!("<body><script>{helper}{script}</script></body>");

    eprintln!("case: JS-8 fetch().then(json) reaches the DOM with status / ok");
    let out = run_page_at(
        engine,
        &page(
            "fetch('data.json').then(function(r){a('s'+r.status+':'+r.ok);return r.json()})\
             .then(function(o){a(o.name+o.n)})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert!(
        out.html().contains("<p>s200:true</p><p>fandhe3</p>"),
        "{}",
        out.html()
    );
    assert_eq!(out.net().completed(), 1);
    assert_eq!(hit_count(&hits), 1);

    eprintln!("case: JS-8 fetch 404 resolves with ok=false");
    let out = run_page_at(
        engine,
        &page("fetch('zzz').then(function(r){a('s'+r.status+':'+r.ok);return r.text()}).then(a)"),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert!(
        out.html().contains("<p>s404:false</p><p>nope</p>"),
        "{}",
        out.html()
    );

    eprintln!("case: JS-8 text() twice and invalid JSON reject");
    let out = run_page_at(
        engine,
        &page(
            "fetch('data.json').then(function(r){return r.text().then(function(){return r.text()})})\
             .catch(function(e){a('twice:'+e.name)});\
             fetch('bad.json').then(function(r){return r.json()}).catch(function(e){a('badjson')})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert!(
        out.html().contains("<p>twice:TypeError</p>"),
        "{}",
        out.html()
    );
    assert!(out.html().contains("<p>badjson</p>"), "{}", out.html());

    eprintln!("case: JS-8 fetch rejects POST / body / unresolvable URL and records it");
    let before = hit_count(&hits);
    let out = run_page_at(
        engine,
        &page(
            "fetch('a',{method:'POST'}).catch(function(){a('post')});\
             fetch('a',{body:'x'}).catch(function(){a('body')});\
             fetch('http://[bad').catch(function(){a('url')})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert!(
        out.html().contains("<p>post</p><p>body</p><p>url</p>"),
        "{}",
        out.html()
    );
    assert_eq!(
        rejections(&out),
        vec![
            (NetRequestKind::Fetch, NetRejectKind::UnsupportedMethod),
            (NetRequestKind::Fetch, NetRejectKind::RequestBody),
            (NetRequestKind::Fetch, NetRejectKind::InvalidUrl),
        ]
    );
    assert_eq!(hit_count(&hits), before);

    eprintln!("case: JS-8 fetch never sends headers / credentials from init");
    let out = run_page_at(
        engine,
        &page(
            "fetch('data.json',{headers:{Authorization:'x'},credentials:'include'})\
             .then(function(r){a('ok'+r.status)})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert!(out.html().contains("<p>ok200</p>"), "{}", out.html());
    assert_eq!(out.bridge_diagnostics().net_options_ignored, 2);
    let recorded = hits.lock().expect("hits");
    let head = recorded.last().expect("request").to_ascii_lowercase();
    assert!(!head.contains("authorization:"), "{head}");
    assert!(!head.contains("cookie:"), "{head}");
    drop(recorded);

    eprintln!("case: JS-8 fetch to an internal address rejects without reaching the server");
    let fetcher = Fetcher::new(FetchOptions::new()).expect("fetcher");
    let before = hit_count(&hits);
    let out = run_page_at(
        engine,
        &page(&format!(
            "fetch('http://127.0.0.1:{port}/dir/data.json').catch(function(e){{a('blocked:'+e.name)}})"
        )),
        "https://example.test/",
        &opts,
        &fetcher,
    );
    assert!(
        out.html().contains("<p>blocked:TypeError</p>"),
        "{}",
        out.html()
    );
    assert_eq!(hit_count(&hits), before);

    // boa ではネイティブ Promise のジョブが drain されず `.catch` が走らない（net.js 冒頭・TASK-30）。
    // reject の中身の確認は V8 だけで行い、要求数・診断は両エンジンで確かめる。
    let promise_runs = engine == "v8";

    eprintln!("case: JS-8 fetch with an already aborted signal never sends a request");
    let (port, hits) = spawn_recording_server(|_| ("200 OK", String::new(), "{}".to_string()));
    let base = format!("http://127.0.0.1:{port}/dir/page.html");
    let helper = "function a(t){var p=document.createElement('p');p.textContent=t;\
                  document.body.appendChild(p)}";
    let page = |script: &str| format!("<body><script>{helper}{script}</script></body>");
    let out = run_page_at(
        engine,
        &page(
            "var c=new AbortController();c.abort();\
             fetch('data.json',{signal:c.signal}).catch(function(e){a('rej:'+e.name)})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert_eq!(hit_count(&hits), 0);
    assert_eq!(out.net().started(), 0);
    assert_eq!(out.bridge_diagnostics().net_options_ignored, 0);
    if promise_runs {
        assert!(
            out.html().contains("<p>rej:AbortError</p>"),
            "{}",
            out.html()
        );
    }

    eprintln!("case: JS-8 aborting right after fetch cancels the queued request");
    let out = run_page_at(
        engine,
        &page(
            "var c=new AbortController();\
             fetch('data.json',{signal:c.signal}).catch(function(e){a('rej:'+e)});\
             c.abort('stop')",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert_eq!(hit_count(&hits), 0);
    assert_eq!(out.net().cancelled(), 1);
    assert_eq!(out.net().completed(), 0);
    if promise_runs {
        assert!(out.html().contains("<p>rej:stop</p>"), "{}", out.html());
    }

    eprintln!("case: JS-8 fetch with a live signal succeeds and does not count it as ignored");
    let out = run_page_at(
        engine,
        &page(
            "var c=new AbortController();\
             fetch('data.json',{signal:c.signal}).then(function(r){a('ok'+r.status)})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert_eq!(hit_count(&hits), 1);
    assert_eq!(out.net().started(), 1);
    assert_eq!(out.net().completed(), 1);
    assert_eq!(out.bridge_diagnostics().net_options_ignored, 0);
    if promise_runs {
        assert!(out.html().contains("<p>ok200</p>"), "{}", out.html());
    }

    eprintln!("case: JS-8 a signal that is not an AbortSignal rejects without a request");
    let before = hit_count(&hits);
    let out = run_page_at(
        engine,
        &page("fetch('data.json',{signal:{}}).catch(function(e){a('rej:'+e.name)})"),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert_eq!(hit_count(&hits), before);
    assert_eq!(out.net().started(), 0);
    if promise_runs {
        assert!(
            out.html().contains("<p>rej:TypeError</p>"),
            "{}",
            out.html()
        );
    }
    eprintln!("case: JS-8 abort after the response and before text() rejects with the reason");
    let out = run_page_at(
        engine,
        &page(
            "var c=new AbortController();fetch('data.json',{signal:c.signal}).then(function(r){c.abort('stop');return r.text();}).then(function(t){a('ok:'+t)},function(e){a('rej:'+e)})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert_eq!(out.net().completed(), 1);
    assert_eq!(out.net().cancelled(), 0);
    if promise_runs {
        assert!(out.html().contains("<p>rej:stop</p>"), "{}", out.html());
        assert!(!out.html().contains("<p>ok:"), "{}", out.html());
    }

    eprintln!(
        "case: JS-8 abort after the response and before json() rejects with AbortError by default"
    );
    let out = run_page_at(
        engine,
        &page(
            "var c=new AbortController();fetch('data.json',{signal:c.signal}).then(function(r){c.abort();return r.json();}).then(function(t){a('ok')},function(e){a('rej:'+e.name)})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert_eq!(out.net().completed(), 1);
    assert_eq!(out.net().cancelled(), 0);
    if promise_runs {
        assert!(
            out.html().contains("<p>rej:AbortError</p>"),
            "{}",
            out.html()
        );
        assert!(!out.html().contains("<p>ok</p>"), "{}", out.html());
    }

    eprintln!(
        "case: JS-8 an aborted body read marks the body used and a second read is a TypeError"
    );
    let out = run_page_at(
        engine,
        &page(
            "var c=new AbortController();fetch('data.json',{signal:c.signal}).then(function(r){c.abort('s');return r.text().catch(function(e){a('first:'+e+':'+r.bodyUsed);return r.text().catch(function(e2){a('second:'+e2.name)})})})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert_eq!(out.net().completed(), 1);
    assert_eq!(out.net().cancelled(), 0);
    if promise_runs {
        assert!(out.html().contains("<p>first:s:true</p>"), "{}", out.html());
        assert!(
            out.html().contains("<p>second:TypeError</p>"),
            "{}",
            out.html()
        );
    }

    eprintln!("case: JS-8 abort after starting text() / json() does not change the value");
    let out = run_page_at(
        engine,
        &page(
            "var c=new AbortController();fetch('data.json',{signal:c.signal}).then(function(r){var p=r.text();c.abort('late');return p;}).then(function(t){a('ok:'+t)},function(e){a('rej:'+e)});var d=new AbortController();fetch('data.json',{signal:d.signal}).then(function(r){var p=r.json();d.abort('late');return p;}).then(function(v){a('json:'+JSON.stringify(v))},function(e){a('rej2:'+e)})",
        ),
        &base,
        &opts,
        &loopback_fetcher(),
    );
    assert_eq!(out.net().completed(), 2);
    assert_eq!(out.net().cancelled(), 0);
    if promise_runs {
        assert!(out.html().contains("<p>ok:{}</p>"), "{}", out.html());
        assert!(out.html().contains("<p>json:{}</p>"), "{}", out.html());
        assert!(!out.html().contains("<p>rej:"), "{}", out.html());
        assert!(!out.html().contains("<p>rej2:"), "{}", out.html());
    }
}

/// 指定パスへの要求回数（ヒットの先頭行の request target で数える）。
fn path_hits(hits: &Hits, path: &str) -> usize {
    hits.lock()
        .map(|h| {
            h.iter()
                .filter(|head| head.split_whitespace().nth(1) == Some(path))
                .count()
        })
        .unwrap_or(usize::MAX)
}

fn module_options() -> PageRunOptions {
    PageRunOptions::default()
        .with_collection(ScriptCollectionOptions::default().with_execute_modules(true))
}

/// JavaScript MIME type で `body` を返す module サーバーの応答。
fn js_response(body: &str) -> (&'static str, String, String) {
    (
        "200 OK",
        "Content-Type: text/javascript\r\n".to_string(),
        body.to_string(),
    )
}

fn outcome_of(out: &PageRunOutput, i: usize) -> ScriptOutcome {
    out.scripts()
        .get(i)
        .expect("script record")
        .outcome()
        .clone()
}

/// ES module のグラフを Fetcher 経由で取得して評価するケース（`JS-4`・`JS-6`・`JS-8`・
/// Issue #1116）。実エンジンが静的 import のグラフ（循環を含む）を link・evaluate できることを確かめる。
///
/// boa は動的 `import()`・TLA が未対応のため V8 のテストだけが呼ぶ（boa への展開は別途判断）。
#[allow(dead_code)]
pub fn run_module_graph(engine: &str) {
    let opts = module_options();

    eprintln!("case: JS-4 module graph with a cycle (inline -> a -> b -> a) is evaluated once");
    let (port, hits) = spawn_recording_server(|path| match path {
        "/a.js" => js_response("import {v} from './b.js'; export const w = v + 1;"),
        "/b.js" => js_response("import './a.js'; export const v = 2;"),
        _ => ("404 Not Found", String::new(), "nope".to_string()),
    });
    let base = format!("http://127.0.0.1:{port}/");
    let html = "<body><script type=module>import {w} from './a.js'; \
        document.body.setAttribute('data-r', String(w)); globalThis.__r = w;</script></body>";
    let out = run_page_at(engine, html, &base, &opts, &loopback_fetcher());
    assert_eq!(
        outcome_of(&out, 0),
        ScriptOutcome::Succeeded,
        "{}",
        out.html()
    );
    assert!(out.html().contains("data-r=\"3\""), "{}", out.html());
    assert_eq!(path_hits(&hits, "/a.js"), 1);
    assert_eq!(path_hits(&hits, "/b.js"), 1);

    eprintln!("case: JS-8 a shared module is fetched and evaluated once across entries");
    let (port, hits) = spawn_recording_server(|path| match path {
        "/shared.js" => js_response(
            "globalThis.__c = (globalThis.__c || 0) + 1; export const n = globalThis.__c;",
        ),
        _ => ("404 Not Found", String::new(), "nope".to_string()),
    });
    let base = format!("http://127.0.0.1:{port}/");
    let html = "<body>\
        <script type=module>import {n} from './shared.js'; document.body.setAttribute('data-a', String(n));</script>\
        <script type=module>import {n} from './shared.js'; document.body.setAttribute('data-b', String(n));</script>\
        </body>";
    let out = run_page_at(engine, html, &base, &opts, &loopback_fetcher());
    assert_eq!(
        outcome_of(&out, 0),
        ScriptOutcome::Succeeded,
        "{}",
        out.html()
    );
    assert_eq!(outcome_of(&out, 1), ScriptOutcome::Succeeded);
    assert!(out.html().contains("data-a=\"1\""), "{}", out.html());
    assert!(out.html().contains("data-b=\"1\""), "{}", out.html());
    assert_eq!(path_hits(&hits, "/shared.js"), 1);

    eprintln!("case: JS-8 non-JS MIME / bare / data: / cross-origin are rejected with a kind");
    let (other, other_hits) = spawn_recording_server(|_| js_response("export {};"));
    let (port, hits) = spawn_recording_server(|path| match path {
        "/text.js" => (
            "200 OK",
            "Content-Type: text/plain\r\n".to_string(),
            "export {};".to_string(),
        ),
        _ => js_response("export {};"),
    });
    let base = format!("http://127.0.0.1:{port}/");
    let cases = [
        (
            "./text.js".to_string(),
            SrcFetchErrorKind::UnsupportedMimeType,
            1,
        ),
        ("foo".to_string(), SrcFetchErrorKind::BareSpecifier, 0),
        (
            "data:text/javascript,export{}".to_string(),
            SrcFetchErrorKind::DisallowedScheme,
            0,
        ),
        (
            format!("http://127.0.0.1:{other}/x.js"),
            SrcFetchErrorKind::CrossOrigin,
            0,
        ),
    ];
    for (spec, kind, expected_hits) in cases {
        let before = hit_count(&hits);
        let html = format!("<body><script type=module>import '{spec}';</script></body>");
        let out = run_page_at(engine, &html, &base, &opts, &loopback_fetcher());
        assert_eq!(
            outcome_of(&out, 0),
            ScriptOutcome::SrcFetchFailed { kind },
            "{spec}"
        );
        assert_eq!(hit_count(&hits) - before, expected_hits, "{spec}");
    }
    assert_eq!(hit_count(&other_hits), 0);

    eprintln!("case: JS-6 module count limit (entry + 63 ok, +64 aborts)");
    let (port, hits) = spawn_recording_server(|_| js_response("export {};"));
    let base = format!("http://127.0.0.1:{port}/");
    let imports = |n: usize| {
        (0..n)
            .map(|i| format!("import './m{i}.js';"))
            .collect::<String>()
    };
    let html = |n: usize| format!("<body><script type=module>{}</script></body>", imports(n));
    let out = run_page_at(engine, &html(63), &base, &opts, &loopback_fetcher());
    assert_eq!(outcome_of(&out, 0), ScriptOutcome::Succeeded);
    let before = hit_count(&hits);
    let out = run_page_at(engine, &html(64), &base, &opts, &loopback_fetcher());
    assert_eq!(
        outcome_of(&out, 0),
        ScriptOutcome::Aborted {
            kind: AbortKind::ScriptCount { limit: 64 },
            message: None
        }
    );
    assert_eq!(hit_count(&hits) - before, 63);

    eprintln!("case: JS-6 module graph depth limit (32 ok, 33 aborts)");
    let chain = |last: usize| {
        spawn_recording_server(move |path| {
            let n: usize = path
                .trim_start_matches("/d")
                .trim_end_matches(".js")
                .parse()
                .unwrap_or(0);
            if n >= last {
                js_response("export {};")
            } else {
                js_response(&format!("import './d{}.js';", n + 1))
            }
        })
    };
    let html = "<body><script type=module>import './d1.js';</script></body>";
    let (port, _) = chain(32);
    let base = format!("http://127.0.0.1:{port}/");
    let out = run_page_at(engine, html, &base, &opts, &loopback_fetcher());
    assert_eq!(outcome_of(&out, 0), ScriptOutcome::Succeeded);
    let (port, hits) = chain(33);
    let base = format!("http://127.0.0.1:{port}/");
    let out = run_page_at(engine, html, &base, &opts, &loopback_fetcher());
    assert_eq!(
        outcome_of(&out, 0),
        ScriptOutcome::Aborted {
            kind: AbortKind::ResourceLimit,
            message: Some("module graph depth limit exceeded".to_string())
        }
    );
    assert_eq!(path_hits(&hits, "/d33.js"), 0);

    eprintln!("case: JS-4 gate off keeps type=module skipped and never fetches");
    let (port, hits) = spawn_recording_server(|_| js_response("export {};"));
    let base = format!("http://127.0.0.1:{port}/");
    let out = run_page_at(
        engine,
        "<body><script type=module>import './a.js';</script></body>",
        &base,
        &PageRunOptions::default(),
        &loopback_fetcher(),
    );
    assert_eq!(outcome_of(&out, 0).as_str(), "skipped");
    assert_eq!(hit_count(&hits), 0);

    eprintln!("case: JS-5 module evaluation failure carries kind / class / identifier only");
    let (port, _hits) = spawn_recording_server(|path| match path {
        "/d.js" => js_response("export const v = 1;"),
        _ => ("404 Not Found", String::new(), "nope".to_string()),
    });
    let base = format!("http://127.0.0.1:{port}/");
    let html = "<body>\
        <script type=module>missingShimApi.run();</script>\
        <script type=module>import {nope} from './d.js?token=SECRET';</script>\
        <script type=module>null.x;</script>\
        </body>";
    let out = run_page_at(engine, html, &base, &opts, &loopback_fetcher());
    let sums: Vec<_> = out
        .scripts()
        .iter()
        .map(|r| {
            r.exception_summary().map(|e| {
                (
                    e.kind().as_str(),
                    e.message_class().as_str(),
                    e.identifier().map(str::to_string),
                )
            })
        })
        .collect();
    assert_eq!(
        sums.first(),
        Some(&Some((
            "ReferenceError",
            "not_defined",
            Some("missingShimApi".to_string())
        )))
    );
    assert_eq!(
        sums.get(2),
        Some(&Some(("TypeError", "read_property", None)))
    );
    let dbg = format!("{:?}", out.scripts());
    assert!(!dbg.contains("SECRET") && !dbg.contains("d.js"), "{dbg}");
    // link / instantiate の失敗は評価失敗ではない（compile 失敗の固定文。分類は対象外）。
    assert_eq!(sums.get(1), Some(&None));
}
/// 動的 `import()` をイベントループ段で取得して完了させるケース（`JS-4`・`JS-6`・`JS-8`・`SEC-2`・
/// Issue #1117）。V8 のみ（boa は動的 `import()` を compile 時に拒否する）。
#[allow(dead_code)]
pub fn run_dynamic_imports(engine: &str) {
    let opts = module_options();

    eprintln!("case: JS-4 dynamic import is fetched, linked with its static import, and applied");
    let (port, hits) = spawn_recording_server(|path| match path {
        "/chunk.js" => js_response("import {k} from './dep.js'; export const v = k + 5;"),
        "/dep.js" => js_response("export const k = 2;"),
        _ => ("404 Not Found", String::new(), "nope".to_string()),
    });
    let base = format!("http://127.0.0.1:{port}/");
    let html = "<body><script type=module>import('./chunk.js').then(m => { \
        document.body.setAttribute('data-d', String(m.v)); globalThis.__d = m.v; });</script></body>";
    let out = run_page_at(engine, html, &base, &opts, &loopback_fetcher());
    assert_eq!(
        outcome_of(&out, 0),
        ScriptOutcome::Succeeded,
        "{}",
        out.html()
    );
    assert!(out.html().contains("data-d=\"7\""), "{}", out.html());
    assert_eq!(path_hits(&hits, "/chunk.js"), 1);
    assert_eq!(path_hits(&hits, "/dep.js"), 1);
    let report = out.dynamic_imports();
    assert_eq!(
        (report.requested(), report.fulfilled(), report.rejected()),
        (1, 1, 0)
    );
    assert!(out.abort().is_none());

    eprintln!("case: JS-4 throwing / top-level-await targets are not counted as fulfilled");
    let (port, _hits) = spawn_recording_server(|path| match path {
        "/throws.js" => js_response("throw new Error('x'); export {};"),
        "/tla.js" => js_response("await new Promise(() => {}); export {};"),
        _ => ("404 Not Found", String::new(), "nope".to_string()),
    });
    let base = format!("http://127.0.0.1:{port}/");
    let html = "<body><script type=module>\
        import('./throws.js').catch(() => document.body.setAttribute('data-t', '1'));\
        import('./tla.js').then(() => document.body.setAttribute('data-p', '1'));\
        </script></body>";
    let out = run_page_at(engine, html, &base, &opts, &loopback_fetcher());
    assert!(out.html().contains("data-t=\"1\""), "{}", out.html());
    assert!(!out.html().contains("data-p=\"1\""), "{}", out.html());
    let report = out.dynamic_imports();
    assert_eq!(
        (
            report.requested(),
            report.fulfilled(),
            report.rejected(),
            report.pending()
        ),
        (2, 0, 1, 1)
    );
    assert_eq!(report.failures().len(), 1);
    assert_eq!(report.failures()[0].as_str(), "module_evaluation_failed");
    assert!(out.abort().is_none());

    eprintln!("case: JS-6 a dynamic module loop is stopped by the remaining script wall time");
    let (port, _hits) = spawn_recording_server(|path| match path {
        "/spin.js" => js_response("for (;;) {} export {};"),
        _ => ("404 Not Found", String::new(), "nope".to_string()),
    });
    let base = format!("http://127.0.0.1:{port}/");
    let limit = Duration::from_millis(500);
    let started = std::time::Instant::now();
    let out = run_page_at(
        engine,
        "<body><script type=module>import('./spin.js').catch(() => {});</script></body>",
        &base,
        &module_options().with_script_wall_time(limit),
        &loopback_fetcher(),
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::WallTime {
            scope: WallTimeScope::Script,
            limit
        })
    );
    assert!(started.elapsed() < Duration::from_millis(1800));

    eprintln!("case: JS-8/SEC-2 non-JS MIME / cross-origin / bare reject with a kind only");
    let (other, other_hits) = spawn_recording_server(|_| js_response("export {};"));
    let (port, _hits) = spawn_recording_server(|path| match path {
        "/text.js" => (
            "200 OK",
            "Content-Type: text/plain\r\n".to_string(),
            "export {};".to_string(),
        ),
        _ => js_response("export {};"),
    });
    let base = format!("http://127.0.0.1:{port}/");
    let html = format!(
        "<body><script type=module>\
         import('./text.js').catch(e => document.body.setAttribute('data-e0', e.message));\
         import('http://127.0.0.1:{other}/x.js').catch(e => document.body.setAttribute('data-e1', e.message));\
         import('foo').catch(e => document.body.setAttribute('data-e2', e.message));\
         </script></body>"
    );
    let out = run_page_at(engine, &html, &base, &opts, &loopback_fetcher());
    for (i, kind) in ["unsupported_mime_type", "cross_origin", "bare_specifier"]
        .iter()
        .enumerate()
    {
        let expected = format!("data-e{i}=\"dynamic import failed: {kind}\"");
        assert!(out.html().contains(&expected), "{expected}: {}", out.html());
    }
    assert_eq!(hit_count(&other_hits), 0);
    let kinds: Vec<&str> = out
        .dynamic_imports()
        .failures()
        .iter()
        .map(|f| f.as_str())
        .collect();
    assert_eq!(
        kinds,
        vec!["unsupported_mime_type", "cross_origin", "bare_specifier"]
    );
    assert!(out.abort().is_none());

    eprintln!(
        "case: JS-6 dynamic import counts toward max_modules (62 static + dyn ok, 63 aborts)"
    );
    let (port, hits) = spawn_recording_server(|_| js_response("export const v = 1;"));
    let base = format!("http://127.0.0.1:{port}/");
    let html = |n: usize| {
        let imports: String = (0..n).map(|i| format!("import './m{i}.js';")).collect();
        format!(
            "<body><script type=module>{imports}import('./dyn.js').then(m => \
             document.body.setAttribute('data-d', String(m.v)));</script></body>"
        )
    };
    let out = run_page_at(engine, &html(62), &base, &opts, &loopback_fetcher());
    assert!(out.html().contains("data-d=\"1\""), "{}", out.html());
    assert!(out.abort().is_none());
    let before = hit_count(&hits);
    let out = run_page_at(engine, &html(63), &base, &opts, &loopback_fetcher());
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::ScriptCount { limit: 64 })
    );
    // 2 回目のページは静的 63 件を取得した後、動的 import の取得に進まない。
    assert_eq!(path_hits(&hits, "/dyn.js"), 1);
    assert_eq!(hit_count(&hits) - before, 63);

    eprintln!("case: JS-6 dynamic import fetch is bounded by the page wall time");
    let (port, _hits) = spawn_recording_server(|path| {
        if path == "/hang.js" {
            std::thread::sleep(Duration::from_secs(4));
        }
        js_response("export const v = 1;")
    });
    let base = format!("http://127.0.0.1:{port}/");
    let limit = Duration::from_millis(1500);
    let started = std::time::Instant::now();
    let out = run_page_at(
        engine,
        "<body><script type=module>import('./hang.js').then(m => \
         document.body.setAttribute('data-d', '1'));</script></body>",
        &base,
        &module_options().with_page_wall_time(limit),
        &loopback_fetcher(),
    );
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::WallTime {
            scope: WallTimeScope::Page,
            limit
        })
    );
    assert!(!out.html().contains("data-d=\"1\""), "{}", out.html());
    assert!(started.elapsed() < Duration::from_secs(4));

    eprintln!("case: JS-4 gate off never fetches a dynamic import");
    let (port, hits) = spawn_recording_server(|_| js_response("export {};"));
    let base = format!("http://127.0.0.1:{port}/");
    let out = run_page_at(
        engine,
        "<body><script type=module>import('./c.js');</script></body>",
        &base,
        &PageRunOptions::default(),
        &loopback_fetcher(),
    );
    assert_eq!(outcome_of(&out, 0).as_str(), "skipped");
    assert_eq!(hit_count(&hits), 0);
    assert_eq!(out.dynamic_imports().requested(), 0);
}

/// React `createRoot` の container 検査（`isValidContainer`: nodeType が 1・9・11）相当の最小 fixture
/// （#1151・`JS-5`）。React #299 の原因が `nodeType` 欠落であることを、React 本体なしで確認する。
fn react_container_check_cases(engine: &str) {
    eprintln!("case: JS-5 isValidContainer-like check passes on a root element");
    let html = "<html><body><div id=\"root\"></div><script>\
        var r = document.getElementById('root');\
        var kind = r === null ? 'null' : typeof r.nodeType;\
        document.body.setAttribute('data-kind', kind);\
        var ok = !!(r && (r.nodeType === 1 || r.nodeType === 9 || r.nodeType === 11));\
        if (!ok) { throw new Error('container check failed: ' + kind); }\
        r.setAttribute('data-ok', '1');\
        </script></body></html>";
    let out = run_page(engine, html, &PageRunOptions::default());
    assert_eq!(outcome_of(&out, 0).as_str(), "succeeded", "{}", out.html());
    assert!(out.html().contains("data-ok=\"1\""), "{}", out.html());
}

pub fn run(engine: &str) {
    let opts = PageRunOptions::default();
    react_container_check_cases(engine);
    timer_cases(engine);
    mutation_observer_cases(engine);
    net_cases(engine);

    eprintln!("case: JS-4 document order + console order");
    let html = format!("<body>{}{}{}</body>", append("1"), append("2"), append("3"));
    let out = run_page(engine, &html, &opts);
    assert!(
        out.html().contains("<p>1</p><p>2</p><p>3</p>"),
        "{}",
        out.html()
    );
    let texts: Vec<&str> = out
        .bridge_diagnostics()
        .console_messages
        .iter()
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(texts, vec!["1", "2", "3"]);
    assert!(out.abort().is_none());

    eprintln!("case: CDP-8 / SEC-2 page scripts do not see the measured layout (#1790)");
    let out = run_page(
        engine,
        "<body><script>document.body.setAttribute('data-l', [typeof getComputedStyle, \
         typeof Element.prototype.getBoundingClientRect, typeof __fandheLayout].join())</script>",
        &opts,
    );
    assert!(
        out.html()
            .contains("data-l=\"undefined,undefined,undefined\""),
        "{}",
        out.html()
    );

    eprintln!("case: JS-4 exception does not stop following scripts");
    let html = format!(
        "<body>{}<script>throw new Error('boom')</script>{}</body>",
        append("1"),
        append("3")
    );
    let out = run_page(engine, &html, &opts);
    assert!(out.html().contains("<p>1</p><p>3</p>"), "{}", out.html());
    match out.scripts()[1].outcome() {
        ScriptOutcome::Exception { message, truncated } => {
            assert!(message.contains("boom"), "{message}");
            assert!(!truncated);
        }
        other => panic!("unexpected: {other:?}"),
    }

    eprintln!("case: JS-4 non-scalar completion value is not an exception (#1134)");
    let out = run_page(
        engine,
        "<body><script>document.body.setAttribute('data-x','1'); ({a:1})</script>\
         <script>document.body.setAttribute('data-arr','2'); [1,2]</script>\
         <script>document.body.setAttribute('data-fn','3'); (function(){})</script>\
         <script>document.body.setAttribute('data-c','4'); ({}) // trailing comment</script>\
         <script>var g = 7; ({})</script>\
         <script>document.body.setAttribute('data-g', String(g))</script></body>",
        &opts,
    );
    for attr in [
        "data-x=\"1\"",
        "data-arr=\"2\"",
        "data-fn=\"3\"",
        "data-c=\"4\"",
        "data-g=\"7\"",
    ] {
        assert!(out.html().contains(attr), "{attr}: {}", out.html());
    }
    assert_eq!(out.scripts().len(), 6);
    for script in out.scripts() {
        assert_eq!(script.outcome(), &ScriptOutcome::Succeeded);
    }
    assert!(out.abort().is_none());

    eprintln!("case: JS-4 real exception keeps side effects and stays Exception (#1134)");
    let out = run_page(
        engine,
        "<body><script>document.body.setAttribute('data-y','1'); throw new Error('boom2')</script>\
         <script>var = ;</script>\
         <script>document.body.setAttribute('data-z','1')</script></body>",
        &opts,
    );
    assert!(out.html().contains("data-y=\"1\""), "{}", out.html());
    assert!(out.html().contains("data-z=\"1\""), "{}", out.html());
    match out.scripts()[0].outcome() {
        ScriptOutcome::Exception { message, .. } => assert!(message.contains("boom2"), "{message}"),
        other => panic!("unexpected: {other:?}"),
    }
    assert!(matches!(
        out.scripts()[1].outcome(),
        ScriptOutcome::Exception { .. }
    ));
    assert_eq!(out.scripts()[2].outcome(), &ScriptOutcome::Succeeded);

    eprintln!("case: JS-4 incomplete control statement stays a syntax error (#1134)");
    let out = run_page(
        engine,
        "<body><script>document.body.setAttribute('data-x','1'); if (true)</script></body>",
        &opts,
    );
    assert!(!out.html().contains("data-x=\"1\""), "{}", out.html());
    assert!(matches!(
        out.scripts()[0].outcome(),
        ScriptOutcome::Exception { .. }
    ));

    eprintln!("case: JS-4 huge exception message stays bounded");
    let out = run_page(
        engine,
        "<body><script>throw new Error('x'.repeat(10000))</script></body>",
        &opts,
    );
    match out.scripts()[0].outcome() {
        // エンジン側が先に 1024 文字へ切り詰めるため `truncated` は問わない（4 KiB の
        // 境界はランナーの単体テストで検証する）。
        ScriptOutcome::Exception { message, .. } => {
            assert!(message.len() <= 4096, "{}", message.len());
        }
        other => panic!("unexpected: {other:?}"),
    }

    eprintln!("case: JS-6 infinite loop is aborted by script wall time");
    let html = format!(
        "<body>{}<script>while(true){{}}</script>{}</body>",
        append("1"),
        append("3")
    );
    let o = PageRunOptions::default().with_script_wall_time(Duration::from_millis(200));
    let out = run_page(engine, &html, &o);
    assert!(out.html().contains("<p>1</p>"), "{}", out.html());
    assert!(!out.html().contains("<p>3</p>"), "{}", out.html());
    match out.scripts()[1].outcome() {
        ScriptOutcome::Aborted { kind, .. } => assert_eq!(
            kind,
            &AbortKind::WallTime {
                scope: WallTimeScope::Script,
                limit: Duration::from_millis(200)
            }
        ),
        other => panic!("unexpected: {other:?}"),
    }
    assert_eq!(out.scripts()[2].outcome().as_str(), "not_executed");

    eprintln!("case: JS-6 page wall time");
    let o = PageRunOptions::default().with_page_wall_time(Duration::from_millis(300));
    let out = run_page(engine, "<body><script>while(true){}</script></body>", &o);
    let abort = out.abort().expect("abort");
    assert_eq!(
        abort.kind(),
        &AbortKind::WallTime {
            scope: WallTimeScope::Page,
            limit: Duration::from_millis(300)
        }
    );

    eprintln!("case: JS-6 globals do not leak between pages (also after abort)");
    let leak = "<body><script>var leaked = 1; globalThis.leaked2 = 2;</script></body>";
    let probe = "<body><script>document.body.setAttribute('data-x', typeof leaked + ',' + typeof leaked2)</script></body>";
    run_page(engine, leak, &opts);
    let out = run_page(engine, probe, &opts);
    assert!(
        out.html().contains("data-x=\"undefined,undefined\""),
        "{}",
        out.html()
    );
    let o = PageRunOptions::default().with_script_wall_time(Duration::from_millis(200));
    run_page(
        engine,
        "<body><script>var leaked = 1; globalThis.leaked2 = 2; while(true){}</script></body>",
        &o,
    );
    let out = run_page(engine, probe, &opts);
    assert!(
        out.html().contains("data-x=\"undefined,undefined\""),
        "{}",
        out.html()
    );

    eprintln!("case: JS-5 currentScript during execution");
    let body = "document.body.setAttribute('data-cs', document.currentScript.textContent)";
    let out = run_page(
        engine,
        &format!("<body><script>{body}</script></body>"),
        &opts,
    );
    assert!(
        out.html().contains(&format!("data-cs=\"{body}\"")),
        "{}",
        out.html()
    );

    eprintln!("case: JS-4 src from local server runs in document order");
    let port = spawn_script_server(
        "var p=document.createElement('p');p.textContent='ext';document.body.appendChild(p)",
    );
    let loopback =
        Fetcher::new(FetchOptions::new().with_allow_private_network_access(true)).expect("fetcher");
    let html = format!(
        "<body>{}<script src=\"/app.js\"></script>{}</body>",
        append("1"),
        append("3")
    );
    let out = run_page_at(
        engine,
        &html,
        &format!("http://127.0.0.1:{port}/"),
        &opts,
        &loopback,
    );
    assert!(
        out.html().contains("<p>1</p><p>ext</p><p>3</p>"),
        "{}",
        out.html()
    );
    // 3 件とも取得・実行まで進んでいる（src 取得失敗でも打ち切りでもない）。
    assert_eq!(out.scripts().len(), 3);
    assert!(out.abort().is_none());
    assert!(
        out.scripts()
            .iter()
            .all(|r| !matches!(r.outcome().as_str(), "src_fetch_failed" | "aborted"))
    );

    eprintln!("case: JS-6 large non-2xx src body is a per-script failure, not a page abort");
    let port = spawn_status_server("404 Not Found", "x".repeat(4096));
    let small = PageRunOptions::default()
        .with_max_src_script_bytes(256)
        .with_max_total_script_bytes(512);
    let html = format!(
        "<body><script src=\"/missing.js\"></script>{}</body>",
        append("after")
    );
    let out = run_page_at(
        engine,
        &html,
        &format!("http://127.0.0.1:{port}/"),
        &small,
        &loopback,
    );
    assert_eq!(out.scripts()[0].outcome().as_str(), "src_fetch_failed");
    assert!(out.abort().is_none(), "{:?}", out.abort());
    assert!(out.html().contains("<p>after</p>"), "{}", out.html());

    eprintln!("case: JS-8 disallowed src is skipped and the page continues");
    let out = run_page(
        engine,
        &format!(
            "<body><script src=\"file:///etc/passwd\"></script><script src=\"http://127.0.0.1:1/a.js\"></script>{}</body>",
            append("2")
        ),
        &opts,
    );
    assert!(out.html().contains("<p>2</p>"), "{}", out.html());
    assert_eq!(out.scripts()[0].outcome().as_str(), "src_fetch_failed");
    assert_eq!(out.scripts()[1].outcome().as_str(), "src_fetch_failed");

    eprintln!("case: JS-4 DOMContentLoaded / load order and readyState");
    let html = "<body><script>\
        console.log('s:' + document.readyState);\
        document.addEventListener('DOMContentLoaded', function () { console.log('dcl:' + document.readyState); });\
        window.addEventListener('load', function () { console.log('load:' + document.readyState); });\
        </script></body>";
    let out = run_page(engine, html, &opts);
    let texts: Vec<&str> = out
        .bridge_diagnostics()
        .console_messages
        .iter()
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(texts, vec!["s:loading", "dcl:interactive", "load:complete"]);
    assert_eq!(
        out.lifecycle()
            .iter()
            .map(|l| l.outcome().clone())
            .collect::<Vec<_>>(),
        vec![LifecycleOutcome::Dispatched, LifecycleOutcome::Dispatched]
    );

    eprintln!("case: JS-4 a throwing listener does not stop the next one");
    let html = "<body><script>\
        document.addEventListener('DOMContentLoaded', function () { throw new Error('bad'); });\
        window.addEventListener('DOMContentLoaded', function () { console.log('second'); });\
        </script></body>";
    let out = run_page(engine, html, &opts);
    assert_eq!(
        out.bridge_diagnostics()
            .console_messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        vec!["second"]
    );
    let errs = &out.bridge_diagnostics().listener_errors;
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert!(errs[0].message.contains("bad"), "{}", errs[0].message);
    assert_eq!(errs[0].summary.kind(), ExceptionKind::Error);

    eprintln!("case: JS-4 listener exceptions are classified and stack is opt-in (#1172)");
    let html = "<body><script>\
        document.addEventListener('DOMContentLoaded', function () { undefinedFn(); });\
        </script></body>";
    let out = run_page(engine, html, &opts);
    let errs = &out.bridge_diagnostics().listener_errors;
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].summary.kind(), ExceptionKind::ReferenceError);
    assert_eq!(
        errs[0].summary.message_class(),
        ExceptionMessageClass::NotDefined
    );
    assert_eq!(errs[0].summary.identifier(), Some("undefinedFn"));
    assert_eq!(errs[0].raw_stack(), None);
    let retain = opts.clone().with_retain_raw_exception_messages(true);
    let out = run_page(engine, html, &retain);
    let errs = &out.bridge_diagnostics().listener_errors;
    assert_eq!(errs.len(), 1, "{errs:?}");
    // stack の形式はエンジン依存（boa は非標準）。存在は前提にせず、上限だけ確認する。
    let stack = errs[0].raw_stack();
    assert!(stack.is_none_or(|s| s.len() <= 1024), "{stack:?}");

    eprintln!("case: JS-6 lifecycle is not fired after an abort");
    let o = PageRunOptions::default().with_script_wall_time(Duration::from_millis(200));
    let out = run_page(
        engine,
        "<body><script>window.addEventListener('load', function () { document.body.setAttribute('data-l', '1'); }); while(true){}</script></body>",
        &o,
    );
    assert!(!out.html().contains("data-l=\""), "{}", out.html());
    assert!(
        out.lifecycle()
            .iter()
            .all(|l| l.outcome().as_str() == "not_fired")
    );

    eprintln!("case: JS-6 listener limit in a script stops following scripts");
    let html = "<body><script>for (var i = 0; i < 1100; i++) { document.addEventListener('t' + i, function () {}); }</script>\
        <script>document.body.setAttribute('data-after', '1')</script></body>";
    let out = run_page(engine, html, &opts);
    assert!(!out.html().contains("data-after=\""), "{}", out.html());
    let abort = out.abort().expect("abort");
    assert_eq!(abort.kind(), &AbortKind::ResourceLimit);
    assert_eq!(abort.index(), Some(0));
    // 原因スクリプト自身の結果も Aborted / ResourceLimit になる。
    assert!(
        matches!(
            out.scripts()[0].outcome(),
            ScriptOutcome::Aborted {
                kind: AbortKind::ResourceLimit,
                ..
            }
        ),
        "{:?}",
        out.scripts()[0].outcome()
    );
    assert!(
        out.lifecycle()
            .iter()
            .all(|l| l.outcome().as_str() == "not_fired")
    );

    eprintln!("case: JS-6 listener limit is recorded even after the op budget is exhausted");
    let tight = PageRunOptions::default().with_bridge_limits(
        fandhe_browser_core::DomBridgeLimits::default().with_max_ops_per_page(200),
    );
    let html = "<body><script>\
        for (var j = 0; j < 400; j++) { try { document.body; } catch (e) {} }\
        for (var i = 0; i < 1100; i++) { document.addEventListener('t' + i, function () {}); }\
        </script><script>document.body.setAttribute('data-after', '1')</script></body>";
    let out = run_page(engine, html, &tight);
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::ResourceLimit)
    );
    assert!(!out.html().contains("data-after=\""), "{}", out.html());

    eprintln!("case: JS-6 listener limit inside DOMContentLoaded skips load");
    let html = "<body><script>\
        document.addEventListener('DOMContentLoaded', function () {\
            for (var i = 0; i < 1100; i++) { window.addEventListener('t' + i, function () {}); }\
        });\
        window.addEventListener('load', function () { document.body.setAttribute('data-load', '1'); });\
        </script></body>";
    let out = run_page(engine, html, &opts);
    assert!(!out.html().contains("data-load=\""), "{}", out.html());
    assert_eq!(
        out.abort().map(|a| a.kind().clone()),
        Some(AbortKind::ResourceLimit)
    );
    assert_eq!(out.lifecycle()[1].outcome().as_str(), "not_fired");

    eprintln!("case: JS-4 tampered Array.prototype does not drop following listeners");
    let html = "<body><script>\
        document.addEventListener('DOMContentLoaded', function () {\
            Array.prototype.indexOf = function () { throw new Error('tampered'); };\
            Array.prototype.slice = function () { throw new Error('tampered'); };\
            Function.prototype.call = function () { throw new Error('tampered'); };\
        });\
        document.addEventListener('DOMContentLoaded', function () { console.log('second'); });\
        </script></body>";
    let out = run_page(engine, html, &opts);
    assert_eq!(
        out.bridge_diagnostics()
            .console_messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        vec!["second"]
    );

    eprintln!("case: JS-4 tampered push/splice/slice/species does not stop once listeners");
    let html = "<body><script>\
        Array.prototype.push = function () { throw new Error('tampered'); };\
        Array.prototype.splice = function () { throw new Error('tampered'); };\
        Array.prototype.slice = function () { throw new Error('tampered'); };\
        Object.defineProperty(Array, Symbol.species, { get: function () { throw new Error('tampered'); } });\
        document.addEventListener('DOMContentLoaded', function () { console.log('first'); }, { once: true });\
        document.addEventListener('DOMContentLoaded', function () { console.log('second'); });\
        window.addEventListener('load', function () { console.log('third'); }, { once: true });\
        </script></body>";
    let out = run_page(engine, html, &opts);
    assert_eq!(
        out.bridge_diagnostics()
            .console_messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "second", "third"]
    );

    eprintln!(
        "case: JS-4 index setters on Array.prototype / Object.prototype do not drop listeners"
    );
    let html = "<body><script>\
        Object.defineProperty(Array.prototype, '0', { set: function () { throw new Error('tampered'); }, get: function () { return undefined; }, configurable: true });\
        Object.defineProperty(Object.prototype, '1', { set: function () { throw new Error('tampered'); }, get: function () { return undefined; }, configurable: true });\
        document.addEventListener('DOMContentLoaded', function () { console.log('first'); }, { once: true });\
        document.addEventListener('DOMContentLoaded', function () { console.log('second'); });\
        window.addEventListener('load', function () { console.log('third'); });\
        </script></body>";
    let out = run_page(engine, html, &opts);
    assert_eq!(
        out.bridge_diagnostics()
            .console_messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "second", "third"]
    );

    eprintln!("case: JS-4 polluted Object.prototype descriptor fields do not drop listeners");
    let html = "<body><script>\
        document.addEventListener('DOMContentLoaded', function () { console.log('first'); });\
        window.addEventListener('load', function () { console.log('second'); });\
        Object.prototype.value = 1;\
        Object.prototype.writable = true;\
        </script></body>";
    let out = run_page(engine, html, &opts);
    assert_eq!(
        out.bridge_diagnostics()
            .console_messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "second"]
    );

    #[cfg(target_os = "linux")]
    {
        eprintln!("case: JS-6 no child process remains");
        assert_eq!(child_process_count(), 0);
    }
}
