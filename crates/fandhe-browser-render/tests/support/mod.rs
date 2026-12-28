//! 偽ホスト結合テストの共有基盤（`host_process.rs` = HostProcess 層、`basic_api.rs` =
//! Renderer 層。RENDER-3・TASK-38・#994・#237）。
//!
//! テストバイナリ自身を `--stdio` 付きで再実行して偽ホストにし、`temp_root/scenario` の行
//! （起動回数ごと）でふるまいを切り替える。両テストバイナリから `mod support;` で取り込む。
//! 外部入力の経路ではないため `unwrap` / `expect` / `panic!` を使う。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fandhe_browser_render::codec::{
    MAX_LOAD_FROZEN_REQUEST_FRAME_BYTES, MAX_SCREENSHOT_RESPONSE_FRAME_BYTES, parse_json,
    read_frame, write_frame,
};
use fandhe_browser_render::host_process::{
    EgressIsolationUnavailable, HOST_ARGS, HostProcessConfig, HostTimeouts, IsolationProbe,
    resolve_host_binary,
};
use serde_json::{Value, json};

const HELLO_OK: &str = include_str!("../fixtures/protocol/hello-ok.json");

// ---------------------------------------------------------------------------
// 偽ホスト側
// ---------------------------------------------------------------------------

pub fn append(path: &Path, text: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open");
    f.write_all(text.as_bytes()).expect("append");
}

pub fn count(root: &Path, name: &str) -> usize {
    std::fs::read_to_string(root.join(name)).map_or(0, |s| s.len())
}

pub fn send(out: &mut impl Write, id: u64, result: Value) {
    let msg = json!({"v": 1, "id": id, "result": result});
    write_frame(out, &serde_json::to_vec(&msg).unwrap(), 1 << 20).expect("write");
}

pub fn send_error(out: &mut impl Write, id: u64, kind: &str) {
    let msg = json!({"v": 1, "id": id, "error": {"kind": kind, "message": "https://secret.example/?t=1"}});
    write_frame(out, &serde_json::to_vec(&msg).unwrap(), 1 << 20).expect("write");
}

/// `rss-after-timeout` の孫の印（[`maybe_run_fake_host`] が見る）。
const LATE_TIMEOUT_ARG: &str = "--late-timeout-writer";

pub fn fake_host() -> ! {
    let cwd = std::env::current_dir().expect("cwd");
    let parent = cwd.parent().expect("parent").to_path_buf();
    // bwrap で隔離されると WorkDir の親は tmpfs で覆われ、`scenario` などが見えない（#1492）。そのとき
    // は WorkDir 自身を作業場所にし、シナリオと本体のプロセス id は親ディレクトリ名
    // （`fhp-<テストの pid>-<シナリオ>`。名前は見える）から読む。
    let isolated = !parent.join("scenario").exists();
    let (root, isolated_name) = if isolated {
        let name = parent
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        (cwd.clone(), Some(name))
    } else {
        (parent, None)
    };
    append(&root.join("spawns"), "x");
    let n = count(&root, "spawns");
    let text = match &isolated_name {
        Some(name) => name
            .strip_prefix("fhp-")
            .and_then(|r| r.split_once('-'))
            .map(|(_, scenario)| scenario.to_string())
            .expect("isolated root name fhp-<pid>-<scenario>"),
        None => std::fs::read_to_string(root.join("scenario")).expect("scenario"),
    };
    let lines: Vec<&str> = text.lines().collect();
    let scenario = lines
        .get(n - 1)
        .or(lines.last())
        .copied()
        .expect("scenario line");
    // 作成と書き込みの間に親が kill しても空の pid ファイルを観測させないよう、
    // 一時ファイルへ書いてから rename で原子的に公開する。
    let tmp = root.join(format!("pid-{n}.tmp"));
    std::fs::write(&tmp, std::process::id().to_string()).expect("pid tmp");
    std::fs::rename(&tmp, root.join(format!("pid-{n}"))).expect("pid");

    #[cfg(unix)]
    if scenario == "dump" {
        use std::os::unix::fs::PermissionsExt;
        let mut names: Vec<String> = std::env::vars_os()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        names.sort();
        // pid 名前空間の観測（RENDER-3）: 見える pid と自分の PPid。
        let mut proc_pids: Vec<u32> = std::fs::read_dir("/proc")
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        proc_pids.sort_unstable();
        let ppid: Option<u32> = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|t| {
                t.lines()
                    .find_map(|l| l.strip_prefix("PPid:")?.trim().parse().ok())
            });
        // FS の可視性の観測（RENDER-3・#1485）: テスト側が `visibility-paths` に 1 行 1 パスで書いた
        // パスが、サンドボックスの内側から見えるか（`/tmp` の兄弟・`$HOME` の既存ファイルが隠れること）。
        let listed: Vec<String> = match (
            &isolated_name,
            std::fs::read_to_string(root.join("visibility-paths")),
        ) {
            (_, Ok(t)) => t
                .lines()
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect(),
            // 隔離時は親が見えないので、テストが置く番兵（`/tmp`・`/var/tmp`・`/dev/shm`）と
            // このクレートの Cargo.toml を名前から組み立てる。
            (Some(name), Err(_)) => {
                let pid = name
                    .strip_prefix("fhp-")
                    .and_then(|r| r.split_once('-'))
                    .map_or("0", |(p, _)| p);
                let mut v = Vec::new();
                for dir in ["/tmp", "/var/tmp", "/dev/shm"] {
                    v.push(format!("{dir}/fb-hp-sentinel-{pid}"));
                    v.push(format!("{dir}/fb-hp-sentinel-{pid}.sock"));
                }
                v.push(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml").to_string());
                v
            }
            (None, Err(_)) => Vec::new(),
        };
        let visible: serde_json::Map<String, Value> = listed
            .iter()
            .map(|l| (l.clone(), json!(std::fs::symlink_metadata(l).is_ok())))
            .collect();
        // tmpfs の容量上限の観測（RENDER-3・#1498）: `/proc/self/mountinfo` の `/tmp`・`/var/tmp`・
        // `/dev/shm` のマウントについて、ファイルシステムの種別と super options（`size=65536k` 等）。
        let mut mounts = serde_json::Map::new();
        if let Ok(t) = std::fs::read_to_string("/proc/self/mountinfo") {
            for line in t.lines() {
                let Some((pre, post)) = line.split_once(" - ") else {
                    continue;
                };
                let mount_point = pre.split_whitespace().nth(4).unwrap_or("");
                let mut post = post.split_whitespace();
                let fstype = post.next().unwrap_or("");
                let super_opts = post.nth(1).unwrap_or("");
                if ["/tmp", "/var/tmp", "/dev/shm"].contains(&mount_point) {
                    mounts.insert(
                        mount_point.to_string(),
                        json!({"fstype": fstype, "super_opts": super_opts}),
                    );
                }
            }
        }
        let obs = json!({
            "mounts": mounts,
            "visible": visible,
            "proc_pids": proc_pids,
            "ppid": ppid,
            "args": std::env::args().skip(1).collect::<Vec<_>>(),
            "env": names,
            "cwd": cwd.to_string_lossy(),
            "mode": std::fs::metadata(&cwd).expect("meta").permissions().mode() & 0o777,
        });
        std::fs::write(root.join("obs-dump.json"), obs.to_string()).expect("obs");
    }

    let mut stdout = std::io::stdout().lock();
    match scenario {
        "hello-timeout" => std::thread::sleep(Duration::from_secs(60)),
        "crash-on-start" => std::process::exit(1),
        // hello 前に RSS 上限を超える（ハンドシェイク中の ResourceLimitExceeded 昇格の確認用）。
        "rss-before-hello" => {
            let mut mem = vec![0u8; 96 * 1024 * 1024];
            for i in (0..mem.len()).step_by(4096) {
                mem[i] = 1;
            }
            std::hint::black_box(&mem);
            std::thread::sleep(Duration::from_secs(60));
        }
        _ => {}
    }
    let mut hello: Value = serde_json::from_str(HELLO_OK).expect("fixture");
    let mut hello = hello["message"].take();
    if scenario == "bad-protocol-range" {
        hello["data"]["protocol"] = json!({"min": 2, "max": 2});
    }
    // `no-viewport` は `set_viewport` を載せない旧ホストを装う（RENDER-8・TASK-133）。`-small` は既定が 1024x768。
    if matches!(scenario, "no-viewport" | "no-viewport-small")
        && let Some(caps) = hello["data"]["capabilities"].as_array_mut()
    {
        caps.retain(|c| c != "set_viewport");
    }
    // `no-full-page` は全ページ撮影を載せない旧ホストを装う（RENDER-9・TASK-134）。
    if scenario == "no-full-page"
        && let Some(caps) = hello["data"]["capabilities"].as_array_mut()
    {
        caps.retain(|c| c != "screenshot.full_page");
    }
    // `no-element` は要素の撮影を載せない旧ホストを装う（RENDER-9・TASK-134）。
    if scenario == "no-element"
        && let Some(caps) = hello["data"]["capabilities"].as_array_mut()
    {
        caps.retain(|c| c != "screenshot.element");
    }
    // `clip`・`no-viewport-small` は `load` のページの範囲の撮影を載せるホストを装う（RENDER-9・TASK-134）。
    if matches!(scenario, "clip" | "no-viewport-small")
        && let Some(caps) = hello["data"]["capabilities"].as_array_mut()
    {
        caps.push(json!("screenshot.page_clip"));
    }
    // 操作モード（`--stdio --interactive`。TASK-123）。`int-no-caps` は版の古いホストを装い、載せない。
    let interactive = std::env::args().any(|a| a == "--interactive");
    if interactive && scenario != "int-no-caps" {
        if let Some(caps) = hello["data"]["capabilities"].as_array_mut() {
            // `int-no-shot` は `screenshot` を申告しない（`call_on_page` も申告を確かめること。TASK-129・MS-11）。
            if scenario == "int-no-shot" {
                caps.retain(|c| c != "screenshot");
            }
            for m in ["dom_snapshot", "act", "wait"] {
                // `int-no-act` は `act` を申告しない（申告のないメソッドを本体が送らないこと。TASK-129・MS-11）。
                if scenario == "int-no-act" && m == "act" {
                    continue;
                }
                caps.push(json!(m));
            }
            // `ick-*` だけが `page_cookies` を載せる（ほかは古いホストを装う。`PROF-7`・TASK-139）。
            if scenario.starts_with("ick-") {
                caps.push(json!("page_cookies"));
            }
        }
        hello["data"]["limits"]["dom_snapshot_frame_bytes"] = json!(12_582_912);
    }
    // `frozen*` は写しの撮影（`load_frozen`・`inspect_dom`）を載せるホストを装う（TASK-135・`CDP-8`・#1625）。
    // `frozen-no-inspect` は `inspect_dom` を、`frozen-no-full-page` は全ページの撮影を、`frozen-no-clip` は範囲の撮影を載せない。
    // `frozen-no-measure` は `measure_frozen` を載せない（#1790）。`frozen-small-html` は `load_frozen` の HTML の上限を 16 バイトと申告する。
    if !interactive
        && scenario.starts_with("frozen")
        && let Some(caps) = hello["data"]["capabilities"].as_array_mut()
    {
        caps.push(json!("load_frozen"));
        if scenario != "frozen-no-inspect" {
            caps.push(json!("inspect_dom"));
        }
        if scenario != "frozen-no-measure" {
            caps.push(json!("measure_frozen"));
        }
        if scenario != "frozen-no-clip" {
            caps.push(json!("screenshot.clip"));
        }
        // `frozen-scroll*` は写しを動かせるホスト（#1874）。`-no-shot`・`-no-measure` は片方の拡張名を載せない。
        if scenario.starts_with("frozen-scroll") {
            for (name, without) in [
                ("screenshot.scroll", "frozen-scroll-no-shot"),
                ("measure_frozen.scroll", "frozen-scroll-no-measure"),
            ] {
                if scenario != without {
                    caps.push(json!(name));
                }
            }
        }
        if scenario == "frozen-no-full-page" {
            caps.retain(|c| c != "screenshot.full_page");
        }
        let limits = &mut hello["data"]["limits"];
        let html_max = if scenario == "frozen-small-html" {
            16
        } else {
            8_388_608
        };
        limits["load_frozen_html_bytes"] = json!(html_max);
        limits["load_frozen_frame_bytes"] = json!(11_250_348);
        limits["inspect_dom_frame_bytes"] = json!(12_582_912);
        limits["inspect_dom_timeout_ms"] = json!(30_000);
    }
    let page_of =
        |loads: usize| json!({"session": "0123456789abcdef0123456789abcdef", "doc_seq": loads});
    write_frame(&mut stdout, &serde_json::to_vec(&hello).unwrap(), 1 << 20).expect("hello");

    let mut stdin = std::io::stdin().lock();
    let mut requests = 0u32;
    // 実ホストと同じく、ページがある間は違う大きさを断る。撮影の寸法は今の大きさ（RENDER-8・TASK-133）。
    let mut viewport = match scenario {
        "no-viewport-small" => (1024u64, 768u64),
        _ => (1280, 800),
    };
    let mut has_page = false;
    // 写しのページの `doc_seq`（実ホストと同じく、撮影の後と、他の要求の処理の前に閉じる）。
    let mut frozen: Option<u64> = None;
    let mut next_doc_seq = 41u64;
    loop {
        let Ok(bytes) = read_frame(&mut stdin, MAX_LOAD_FROZEN_REQUEST_FRAME_BYTES) else {
            // `int-linger` は標準入力が閉じても自発的には終わらない（停止がホスト本体へ伝わったことを、
            // EOF での自発終了と区別して確かめる。#1648）。
            if scenario == "int-linger" {
                std::thread::sleep(Duration::from_secs(60));
            }
            std::process::exit(0);
        };
        let v = parse_json(&bytes).expect("request json");
        let id = v["id"].as_u64().expect("id");
        let method = v["method"].as_str().expect("method").to_string();
        requests += 1;
        // 受けた要求の内容を記録する（Renderer 層の試験が URL・selector・full_page を検証する）。
        let params = &v["params"];
        let logged = match method.as_str() {
            "load" => format!("load {}", params["url"].as_str().unwrap_or("")),
            "screenshot" => match (params["selector"].as_str(), params["doc_seq"].as_u64()) {
                (Some(sel), _) => format!("screenshot selector={sel}"),
                (None, Some(seq)) => {
                    let extra = |key| params.get(key).map(|v| format!(" {key}={v}"));
                    format!(
                        "screenshot doc_seq={seq} full_page={}{}{}",
                        params["full_page"],
                        extra("clip").unwrap_or_default(),
                        extra("scroll").unwrap_or_default()
                    )
                }
                (None, None) => match params.get("clip") {
                    Some(clip) => {
                        format!("screenshot full_page={} clip={clip}", params["full_page"])
                    }
                    None => format!("screenshot full_page={}", params["full_page"]),
                },
            },
            "load_frozen" => format!(
                "load_frozen {} html={}",
                params["url"].as_str().unwrap_or(""),
                params["html"].as_str().unwrap_or("")
            ),
            "inspect_dom" => format!("inspect_dom params={}", v.get("params").is_some()),
            "measure_frozen" => format!("measure_frozen {params}"),
            "set_viewport" => format!("set_viewport {}x{}", params["width"], params["height"]),
            "visibility" | "bounding_box" => {
                format!("{method} {}", params["selector"].as_str().unwrap_or(""))
            }
            // 操作の種類と `values`・`key` を記録する（`fill` の `text` は記録しない。#1674）。
            "act" => {
                let a = &params["action"];
                format!("act {} values={} key={}", a["kind"], a["values"], a["key"])
            }
            other => other.to_string(),
        };
        append(&root.join("requests"), &format!("{logged}\n"));
        match (scenario, method.as_str()) {
            ("crash-after-hello", _) => std::process::exit(1),
            ("crash-on-screenshot", "screenshot") => std::process::exit(1),
            ("hang-load", "load")
            | ("hang-query", "screenshot" | "visibility" | "bounding_box") => {
                std::thread::sleep(Duration::from_secs(60));
            }
            ("slow-shutdown", "shutdown") => std::thread::sleep(Duration::from_secs(60)),
            ("not-found", "visibility" | "bounding_box") => {
                send_error(&mut stdout, id, "not_found");
                continue;
            }
            ("bad-base64", "screenshot") => {
                send(
                    &mut stdout,
                    id,
                    json!({"format": "png", "width": 4, "height": 4, "data_base64": "!!!!"}),
                );
                continue;
            }
            ("not-png", "screenshot") => {
                send(
                    &mut stdout,
                    id,
                    json!({"format": "png", "width": 4, "height": 4, "data_base64": "aGVsbG8gd29ybGQ="}),
                );
                continue;
            }
            ("redirect-private" | "redirect-public", "load") => {
                append(&root.join("loads"), "x");
                let final_url = if scenario == "redirect-private" {
                    "http://127.0.0.1/"
                } else {
                    "https://example.com/"
                };
                send(
                    &mut stdout,
                    id,
                    json!({"final_url": final_url, "status": 200}),
                );
                continue;
            }
            ("crash-on-bbox", "bounding_box") => std::process::exit(1),
            ("garbage-on-screenshot", "screenshot") => {
                write_frame(&mut stdout, b"not json", 1 << 20).expect("garbage");
                continue;
            }
            // 起動回数に頼らない形（隔離下では起動ごとに作業場所が変わり数えられない）: `/stuck` の load だけ時間切れ。
            ("timeout-on-stuck", "load")
                if params["url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with("/stuck")) =>
            {
                send_error(&mut stdout, id, "timeout");
                continue;
            }
            ("host-timeout", "load") | ("shot-host-timeout", "screenshot") => {
                send_error(&mut stdout, id, "timeout");
                continue;
            }
            ("wrong-result", "screenshot") => {
                send(&mut stdout, id, json!({"visible": true}));
                continue;
            }
            // 長さヘッダだけを送る（本文は送らない）。クライアントがメソッド別上限で確保前に
            // 弾くことの確認（1 MiB 超 24 MiB 未満の visibility / 24 MiB 超の screenshot）。
            ("oversize-visibility", "visibility") => {
                stdout
                    .write_all(&(2u32 * 1024 * 1024).to_le_bytes())
                    .expect("hdr");
                stdout.flush().expect("flush");
                std::thread::sleep(Duration::from_secs(60));
            }
            ("oversize-screenshot", "screenshot") => {
                let len = u32::try_from(MAX_SCREENSHOT_RESPONSE_FRAME_BYTES + 1).expect("len");
                stdout.write_all(&len.to_le_bytes()).expect("hdr");
                stdout.flush().expect("flush");
                std::thread::sleep(Duration::from_secs(60));
            }
            ("garbage-frame", _) => {
                write_frame(&mut stdout, b"not json", 1 << 20).expect("garbage");
                continue;
            }
            ("oversize-frame", _) => {
                stdout
                    .write_all(&0x7fff_ffffu32.to_le_bytes())
                    .expect("hdr");
                stdout.flush().expect("flush");
                std::thread::sleep(Duration::from_secs(60));
            }
            ("id-mismatch", _) => {
                send(
                    &mut stdout,
                    id + 1000,
                    json!({"final_url": "https://example.com/", "status": 200}),
                );
                continue;
            }
            ("stderr-flood", _) => {
                let mut err = std::io::stderr();
                err.write_all(&vec![b'x'; 20_000]).expect("stderr");
                err.write_all(b"\ntail-marker https://a.example/p?token=secret\n")
                    .expect("stderr");
                err.flush().expect("flush");
                std::process::exit(1);
            }
            ("int-dom-timeout", "dom_snapshot")
            | ("int-wait-timeout", "wait")
            | ("int-shot-timeout", "screenshot") => {
                send_error(&mut stdout, id, "timeout");
                continue;
            }
            ("int-hang-dom", "dom_snapshot") => std::thread::sleep(Duration::from_secs(60)),
            // 申告していない `act`・`screenshot` が届いたら終わる（届かないことを、ホストが残ることで確かめる）。
            ("int-no-act", "act") | ("int-no-shot", "screenshot") => std::process::exit(3),
            // `act` の成功の応答の `page` を要求と合わない値にする（`ip-sess`: 別のセッション、`ip-old`: 要求より古い
            // 文書番号。本体がホストを破棄すること。#1663）。
            ("ip-sess", "act") => {
                let page = json!({"session": "fedcba9876543210fedcba9876543210", "doc_seq": count(&root, "loads")});
                send(&mut stdout, id, json!({"page": page, "navigated": false}));
                continue;
            }
            // 同じセッションで文書番号を 1 つ進め `navigated: true` を返す（本体が受け入れること。#1698）。
            ("ip-new", "act") => {
                let page = page_of(count(&root, "loads") + 1);
                send(&mut stdout, id, json!({"page": page, "navigated": true}));
                continue;
            }
            ("ip-old", "act") => {
                send(
                    &mut stdout,
                    id,
                    json!({"page": page_of(0), "navigated": false}),
                );
                continue;
            }
            // `act` に指定の kind のエラーを返す（`ia-<kind>`。Linux の relay UDS のパス上限に収めるため短い接頭辞。TASK-128）。
            (sc, "act") if sc.starts_with("ia-") => {
                send_error(&mut stdout, id, &sc["ia-".len()..]);
                continue;
            }
            // `navigator.webdriver` の確認の失敗（SEC-5・#1609）を装う（TASK-127）。
            ("int-unsupported", "load") if interactive => {
                send_error(&mut stdout, id, "unsupported");
                continue;
            }
            // `ick-many` は件数の上限を超え、`ick-ui` は URL に userinfo を入れ、`ick-raw` は正規化前の URL を返す。申告しないホストに届いたら終わる。
            (sc, "page_cookies") => {
                let (url, n) = match sc {
                    "ick-ok" => ("https://example.com/", 2),
                    "ick-many" => ("https://example.com/", 51),
                    "ick-ui" => ("https://u:mark-p@example.com/", 1),
                    "ick-raw" => ("https://EXAMPLE.com/mark-p", 1),
                    "ick-timeout" => {
                        send_error(&mut stdout, id, "timeout");
                        continue;
                    }
                    _ => std::process::exit(3),
                };
                let cookies: Vec<_> = (0..n).map(|i| format!("k{i}=mark-v; Path=/")).collect();
                let page = page_of(count(&root, "loads"));
                send(
                    &mut stdout,
                    id,
                    json!({"page": page, "url": url, "cookies": cookies}),
                );
                continue;
            }
            // 現在の URL に userinfo を入れて返す（本体が拒否すること。TASK-127）。
            ("int-userinfo", "dom_snapshot") => {
                send(
                    &mut stdout,
                    id,
                    json!({
                        "page": page_of(count(&root, "loads")),
                        "url": "https://u:p@example.com/",
                        "html": "<html data-fandhe-n=\"0\"></html>",
                        "element_count": 1,
                        "snapshot": "s1",
                        "excluded": {"iframes": 0, "shadow_roots": 0}
                    }),
                );
                continue;
            }
            // 時間切れの応答の前に上限を超える。応答は孫が出す（kill されるホスト自身は書けない）: 孫は標準入力の
            // EOF（監視がホストを kill した）を待ってから時間切れを書くため、応答が届く時には上限超過が確定している。
            ("rss-after-timeout", "load") => {
                // 孫の標準入力の書き口を持ち続ける（落とすと EOF になる）。wait しない: ホストは監視に kill される。
                #[allow(clippy::zombie_processes)]
                let _writer = std::process::Command::new(std::env::current_exe().expect("exe"))
                    .args([LATE_TIMEOUT_ARG, &id.to_string()])
                    .stdin(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .expect("late writer");
                let mut mem = vec![0u8; 96 * 1024 * 1024];
                for i in (0..mem.len()).step_by(4096) {
                    mem[i] = 1;
                }
                std::hint::black_box(&mem);
                std::thread::sleep(Duration::from_secs(60));
            }
            // 時間切れを返してから終了する。応答は孫が出す: 孫はホストがゾンビになったのを `ps` で見てから書くため、
            // 応答が届く時にはクライアントの `try_wait` がホストの終了を観測できる（固定の待ちを使わない）。
            #[cfg(unix)]
            ("exit-after-timeout", "load") => {
                // wait しない: ホストが先に exit(0) してゾンビになるまで孫は応答を書かないため、待つと応答が出ない。
                #[allow(clippy::zombie_processes)]
                let _writer = std::process::Command::new(std::env::current_exe().expect("exe"))
                    .args([
                        LATE_TIMEOUT_ARG,
                        &id.to_string(),
                        &std::process::id().to_string(),
                    ])
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .expect("late writer");
                std::process::exit(0);
            }
            ("rss", _) => {
                let mut mem = vec![0u8; 96 * 1024 * 1024];
                for i in (0..mem.len()).step_by(4096) {
                    mem[i] = 1;
                }
                std::hint::black_box(&mem);
                std::thread::sleep(Duration::from_secs(60));
            }
            _ => {}
        }
        let _ = requests;
        let frozen_seq = frozen.take_if(|_| {
            !(matches!(method.as_str(), "inspect_dom" | "measure_frozen")
                || (method == "screenshot" && params["doc_seq"].is_u64()))
        });
        if frozen_seq.is_some() {
            // 写しのページを閉じた（今のページは無い。本体は次の要求の前に読み直す）。
            has_page = false;
        }
        match method.as_str() {
            "load_frozen" => {
                has_page = false;
                next_doc_seq += 1;
                frozen = Some(next_doc_seq);
                send(&mut stdout, id, json!({"doc_seq": next_doc_seq}));
            }
            "inspect_dom" => {
                let Some(seq) = frozen else {
                    send_error(&mut stdout, id, "invalid_state");
                    continue;
                };
                let seq = if scenario == "frozen-seq-mismatch" {
                    seq + 1
                } else {
                    seq
                };
                let html = Some("http://www.w3.org/1999/xhtml");
                send(
                    &mut stdout,
                    id,
                    json!({
                        "doc_seq": seq,
                        "elements": [
                            {"ns": html, "name": "html", "attrs": []},
                            {"ns": html, "name": "p", "attrs": [["id", "a"]]},
                            {"ns": null, "name": "x-y", "attrs": []}
                        ],
                        "frames": 0,
                        "shadow_roots": 1
                    }),
                );
            }
            "measure_frozen" => {
                let seq = frozen.take();
                if scenario == "frozen-stale" || seq != params["doc_seq"].as_u64() {
                    send_error(&mut stdout, id, "stale");
                    continue;
                }
                let style = json!({"display": "block", "visibility": "visible", "cursor": null, "edges": null});
                let mut elements = vec![
                    json!([0, 0, 0, 1280, 800]),
                    json!([0, 8, 16.5, 30, 18]),
                    json!([0]),
                ];
                if scenario == "frozen-measure-short" {
                    elements.pop();
                }
                let seq = seq.map(|s| s + u64::from(scenario == "frozen-measure-seq"));
                let mut result = json!({"doc_seq": seq, "styles": [style], "elements": elements});
                // `-dropped` は求めた位置を返さず、`-extra` は求めていない位置を返す（どちらも決まりの外）。
                if let Some(scroll) = params.get("scroll") {
                    if scenario != "frozen-scroll-dropped" {
                        result["scroll"] = scroll.clone();
                    }
                } else if scenario == "frozen-scroll-extra" {
                    result["scroll"] = json!([0, 0]);
                }
                send(&mut stdout, id, result);
            }
            "screenshot" if params["doc_seq"].is_u64() => {
                let seq = frozen.take();
                if scenario == "frozen-stale" || seq != params["doc_seq"].as_u64() {
                    send_error(&mut stdout, id, "stale");
                    continue;
                }
                let clip = &params["clip"];
                let width = clip["width"].as_u64().unwrap_or(viewport.0);
                let height = if params["full_page"] == json!(true) {
                    2400
                } else {
                    clip["height"].as_u64().unwrap_or(viewport.1)
                };
                send(
                    &mut stdout,
                    id,
                    json!({"format": "png", "width": width, "height": height, "data_base64": "iVBORw0KGgo="}),
                );
            }
            "load" => {
                has_page = true;
                append(&root.join("loads"), "x");
                let url = v["params"]["url"].as_str().expect("url").to_string();
                let mut res = json!({"final_url": url, "status": 200});
                if interactive {
                    res["page"] = page_of(count(&root, "loads"));
                }
                send(&mut stdout, id, res);
            }
            "dom_snapshot" => {
                send(
                    &mut stdout,
                    id,
                    json!({
                        "page": page_of(count(&root, "loads")),
                        "url": "https://example.com/",
                        "html": "<html data-fandhe-n=\"0\"></html>",
                        "element_count": 1,
                        "snapshot": "s1",
                        "excluded": {"iframes": 0, "shadow_roots": 0}
                    }),
                );
                // 応答を返した直後に落ちる（次の要求の前のクラッシュ。#1638）。
                if scenario == "int-exit-after-dom" {
                    std::process::exit(1);
                }
            }
            "act" => send(
                &mut stdout,
                id,
                json!({"page": page_of(count(&root, "loads")), "navigated": false}),
            ),
            "wait" => send(
                &mut stdout,
                id,
                json!({"page": page_of(count(&root, "loads"))}),
            ),
            "set_viewport" => {
                let size = (
                    params["width"].as_u64().expect("width"),
                    params["height"].as_u64().expect("height"),
                );
                // `reject-viewport` は起動直後の `set_viewport` も断るホストを装う（RENDER-8）。
                if scenario == "reject-viewport" || (has_page && size != viewport) {
                    send_error(&mut stdout, id, "invalid_state");
                } else {
                    viewport = size;
                    send(&mut stdout, id, json!({}));
                }
            }
            "screenshot" => {
                // 要素の撮影の誤り（RENDER-9・TASK-134）。決まったセレクタでホストの kind を返す。
                let kind = match params["selector"].as_str() {
                    Some("#none") => Some("not_found"),
                    Some("#zero") => Some("not_actionable"),
                    Some("#huge") => Some("too_large"),
                    _ => None,
                };
                if let Some(kind) = kind {
                    send_error(&mut stdout, id, kind);
                    continue;
                }
                // 範囲の撮影（RENDER-9・TASK-134）。x が 1280 以上なら、はみ出しとして `invalid_params`。
                let clip = &params["clip"];
                if clip["x"].as_u64().is_some_and(|x| x >= 1280) {
                    send_error(&mut stdout, id, "invalid_params");
                    continue;
                }
                // 要素の撮影は 120x18（`bounding_box` の答えを丸めた大きさ）。範囲は要求の大きさ。
                let (width, height) = if params["selector"].is_string() {
                    (120, 18)
                } else if let (Some(w), Some(h)) = (clip["width"].as_u64(), clip["height"].as_u64())
                {
                    (w, h)
                } else if params["full_page"] == json!(true) {
                    (viewport.0, 2400)
                } else {
                    viewport
                };
                send(
                    &mut stdout,
                    id,
                    json!({"format": "png", "width": width, "height": height, "data_base64": "iVBORw0KGgo="}),
                );
            }
            "visibility" => {
                let visible = params["selector"].as_str() != Some("#hidden");
                send(&mut stdout, id, json!({"visible": visible}));
            }
            "bounding_box" => send(
                &mut stdout,
                id,
                json!({"x": 8.5, "y": -2, "width": 120.25, "height": 18}),
            ),
            _ => {
                send(&mut stdout, id, json!({}));
                std::process::exit(0);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// テスト側
// ---------------------------------------------------------------------------

pub struct Root(pub PathBuf);

impl Root {
    pub fn new(name: &str, scenario: &str) -> Self {
        let p = std::env::temp_dir().join(format!("fandhe-hp-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("mkdir");
        std::fs::write(p.join("scenario"), scenario).expect("scenario");
        Self(p)
    }
    /// bwrap は WorkDir の親も tmpfs で隠すため、隔離時の偽ホストは親の `scenario` などを読めない
    /// （RENDER-3・#1485・#1492）。そこで偽ホストは WorkDir を作業場所にし、シナリオとテストの pid を
    /// 親ディレクトリ名 `fhp-<pid>-<scenario>`（名前だけは見える）から読む。結果の読み取りは
    /// `HostProcess::workdir_path()` を使う。UDS のパス上限（`RELAY_UDS_PATH_MAX_BYTES`）を超えない
    /// よう、短い名前の `/tmp` 直下に作る。`tag` は呼び出し側の識別用（名前には使わない）。
    #[cfg(target_os = "linux")]
    pub fn new_visible(_tag: &str, scenario: &str) -> Self {
        let p = PathBuf::from("/tmp").join(format!("fhp-{}-{scenario}", std::process::id()));
        // WorkDir 名（`fandhe-render-<pid>-<19 桁>-<連番>`）の最大長 + ソケット名で上限を確かめる。
        let worst = p.to_string_lossy().len()
            + "/fandhe-render-4194304-".len()
            + 19
            + "-9999".len()
            + "/egress-proxy.sock".len();
        assert!(
            worst <= fandhe_browser_render::host_process::RELAY_UDS_PATH_MAX_BYTES,
            "root {p:?} is too long for a relay UDS ({worst} bytes)"
        );
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("mkdir /tmp root");
        std::fs::write(p.join("scenario"), scenario).expect("scenario");
        Self(p)
    }
    /// 隔離なし（`IsolationProbe::Unavailable`）に固定した設定。実行環境の bwrap の有無で
    /// 既存の結合テストの挙動が変わらないようにする（RENDER-3・#1436）。
    pub fn config(&self, timeouts: HostTimeouts) -> HostProcessConfig {
        self.config_system(timeouts)
            .with_isolation_probe(IsolationProbe::Unavailable(
                EgressIsolationUnavailable::SandboxToolNotFound,
            ))
            // 既定の stderr 警告（RENDER-3・#1451）は CI ログを埋めるため、テストでは捨てる。
            // 警告の仕様は `with_warning_sink` を使うテストで検証する。
            .with_isolation_warning(std::sync::Arc::new(|_| {}))
    }
    /// 隔離可否を実環境で判定する設定（`IsolationProbe::System`）。
    pub fn config_system(&self, timeouts: HostTimeouts) -> HostProcessConfig {
        let exe = std::env::current_exe().expect("exe");
        let copy = exe;
        let bin = resolve_host_binary(Some(&copy), None, None).expect("binary");
        HostProcessConfig::new(bin)
            .with_timeouts(timeouts)
            .with_temp_root(self.0.clone())
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn base_timeouts() -> HostTimeouts {
    HostTimeouts::default().with_shutdown_grace(Duration::from_secs(1))
}

#[cfg(unix)]
pub fn short_timeouts() -> HostTimeouts {
    HostTimeouts::default()
        .with_handshake(Duration::from_secs(5))
        .with_load_default(Duration::from_millis(300))
        .with_load_grace(Duration::from_millis(100))
        .with_screenshot(Duration::from_millis(300))
        .with_element_query(Duration::from_millis(300))
        .with_shutdown_grace(Duration::from_millis(300))
}

#[cfg(unix)]
pub fn child_pid(root: &Root, n: usize) -> u32 {
    child_pid_in(&root.0, n)
}

/// `dir`（偽ホストの作業場所。隔離時は WorkDir）にある `pid-<n>` を読む。
#[cfg(unix)]
pub fn child_pid_in(dir: &Path, n: usize) -> u32 {
    std::fs::read_to_string(dir.join(format!("pid-{n}")))
        .expect("pid file")
        .trim()
        .parse()
        .expect("pid")
}

#[cfg(unix)]
pub fn assert_gone(pid: u32) {
    if cfg!(target_os = "linux") {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "child {pid} must have been killed and reaped"
        );
    }
}
/// 偽ホストとして再実行された場合は `fake_host` で終了しない。通常実行なら何もしない。
///
/// 隔離のラッパー越しに起動された場合は、`HOST_ARGS` に egress オプションが 1 組続く
/// （`--egress-relay-uds <path>`・`--egress-proxy-port <port>`。#1436）。その後ろに起動時の一覧の組が続くことがある。
pub fn maybe_run_fake_host() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [arg, id, after @ ..] = args.as_slice()
        && arg == LATE_TIMEOUT_ARG
    {
        match after {
            // ホストの pid を渡されたら、ホストがゾンビになる（または消える）まで待つ。
            [pid] => {
                while !exited(pid) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            // 渡されなければ標準入力の EOF（監視がホストを kill した）を待つ。
            _ => {
                let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            }
        }
        send_error(&mut std::io::stdout(), id.parse().expect("id"), "timeout");
        std::process::exit(0);
    }
    // 操作モードでは `--stdio` の直後に `--interactive` が入る（TASK-123）。
    let mut args = args;
    if args.get(1).is_some_and(|a| a == "--interactive") {
        args.remove(1);
    }
    let base = HOST_ARGS.len();
    let is_host = args.get(..base).is_some_and(|a| a == HOST_ARGS)
        && match args.get(base..) {
            Some([]) => true,
            // 起動時の一覧は egress の後ろに `--allowed-target <url>` の組で続く（TASK-134）。
            Some([opt, _, targets @ ..]) => {
                (opt == "--egress-relay-uds" || opt == "--egress-proxy-port")
                    && targets
                        .chunks(2)
                        .all(|c| c.len() == 2 && c[0] == "--allowed-target")
            }
            _ => false,
        };
    if is_host {
        fake_host();
    }
}

/// `pid` のプロセスが終了済み（ゾンビか、もう無い）か。`ps` を起動できなければ終了済みとみなす（待ち続けない）。
fn exited(pid: &str) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .map(|o| {
            let stat = String::from_utf8_lossy(&o.stdout);
            let stat = stat.trim();
            stat.is_empty() || stat.starts_with('Z')
        })
        .unwrap_or(true)
}

/// 自前テストランナー（`harness = false`）。1 件でも失敗すれば exit 1。
pub fn run(label: &str, tests: Vec<(&str, fn())>) {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let mut failed = 0;
    for (name, f) in tests {
        match catch_unwind(AssertUnwindSafe(f)) {
            Ok(()) => println!("test {name} ... ok"),
            Err(_) => {
                println!("test {name} ... FAILED");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        println!("{failed} test(s) failed");
        std::process::exit(1);
    }
    println!("all {label} tests passed");
}
