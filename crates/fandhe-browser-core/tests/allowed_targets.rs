//! 起動時に許す内側の宛先の一覧（[`AllowedTarget`]・[`AllowedTargets`]）を crate 外から
//! 公開 API だけで確かめる結合テスト（`RENDER-3`・`SEC-2`・TASK-134・MS-12。
//! 決定記録 `docs/decisions/2026-12-10-local-app-and-mcp-capture.md`）。
//!
//! 照合（`permits`）は取得の検査点へつなぐまで crate 内に閉じているため、ここでは構築と拒否だけを見る。

use fandhe_browser_core::{AllowedTarget, AllowedTargets, Error};

/// `RENDER-3`・`SEC-2`: 受ける書き方から作れ、表記ゆれ（大文字・先頭の 0・末尾の `/`）は同じ宛先になる。
#[test]
fn render_3_allowed_target_parses_from_outside_the_crate() {
    for target in [
        "http://localhost:3000",
        "https://127.0.0.1:8443",
        "http://[::1]:8080",
        "http://10.0.0.5:80",
    ] {
        assert!(AllowedTarget::parse(target).is_ok(), "{target}");
    }
    assert_eq!(
        AllowedTarget::parse("http://LocalHost:03000/").ok(),
        AllowedTarget::parse("http://localhost:3000").ok(),
    );
    assert_ne!(
        AllowedTarget::parse("https://localhost:3000").ok(),
        AllowedTarget::parse("http://localhost:3000").ok(),
    );
}

/// `RENDER-3`・`SEC-2`: 入れられない宛先は構築時に `InvalidInput` で断る（代表）。
#[test]
fn render_3_allowed_target_rejects_unlistable_targets_from_outside_the_crate() {
    for target in [
        "http://localhost",             // ポートの省略
        "http://localhost:*",           // ワイルドカード
        "http://example.com:3000",      // localhost 以外の名前
        "http://localhost:3000/app",    // パス
        "http://0.0.0.0:3000",          // 未指定
        "http://169.254.169.254:80",    // リンクローカル（メタデータ）
        "http://100.100.100.200:80",    // クラウドの管理用
        "http://[fd00:ec2::254]:80",    // クラウドの管理用（IPv6）
        "http://192.0.0.192:80",        // クラウドの管理用（Oracle）
        "http://[fd00:42::42]:80",      // クラウドの管理用（Scaleway）
        "http://[::ffff:127.0.0.1]:80", // IPv4 の埋め込み
    ] {
        let err = AllowedTarget::parse(target).expect_err(target);
        assert!(matches!(err, Error::InvalidInput { .. }), "{target}: {err}");
    }
    let err = AllowedTarget::parse("http://169.254.169.254:80").expect_err("link-local");
    assert_eq!(
        err.to_string(),
        "invalid input: allowed target address is not permitted: 169.254.169.254"
    );
}

/// `RENDER-3`・`SEC-2`: 既定の一覧は空（従来どおり内側の宛先を何も許さない）。作った一覧は空でない。
#[test]
fn render_3_allowed_targets_default_is_empty() {
    assert!(AllowedTargets::default().is_empty());
    assert!(AllowedTargets::new([]).is_empty());
    let target = AllowedTarget::parse("http://localhost:3000").expect("valid target");
    assert!(!AllowedTargets::new([target]).is_empty());
}
