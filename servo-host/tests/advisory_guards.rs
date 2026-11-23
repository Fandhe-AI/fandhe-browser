//! `servo-host/deny.toml` の advisory 例外の根拠を固定するテスト。
//!
//! RUSTSEC-2026-0594（cookie の private cookie の nonce の再利用）は、上げられない
//! cookie 0.16.x（webdriver 経由の servo 推移依存）で `private` feature が無効であることを
//! 例外の根拠にしている。Cargo.lock は全ターゲットの依存を 1 つにまとめて記録し、
//! 有効な optional 依存だけを載せるため、`private` が有効になると `aes-gcm` が
//! cookie 0.16.x の依存に現れる。それを検出したら失敗させ、例外の見直しを促す。

use std::path::Path;

#[test]
fn rustsec_2026_0594_cookie_0_16_private_feature_is_disabled() {
    let lock_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock");
    let lock = std::fs::read_to_string(&lock_path).expect("read servo-host/Cargo.lock");

    let cookie_016: Vec<&str> = lock
        .split("[[package]]")
        .filter(|pkg| pkg.contains("\nname = \"cookie\"\n") && pkg.contains("\nversion = \"0.16."))
        .collect();
    // 0.16 系が無くなったら deny.toml の例外は unused-ignored-advisory で落ちる。
    // ここでは 0.16 系が残っている間の前提だけを確かめる。
    for pkg in &cookie_016 {
        for forbidden in ["\"aes-gcm\"", "\"aes-gcm ", "\"rand\"", "\"rand "] {
            assert!(
                !pkg.contains(forbidden),
                "cookie 0.16.x now depends on {forbidden} (private feature enabled); \
                 revisit the RUSTSEC-2026-0594 ignore in servo-host/deny.toml:\n{pkg}"
            );
        }
    }
}
