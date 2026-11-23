//! `servo-host/deny.toml` の advisory 例外の根拠を固定するテスト。
//!
//! RUSTSEC-2026-0594（cookie の private cookie の nonce の再利用）は、上げられない
//! cookie 0.16.x（webdriver 経由の servo 推移依存）で `private` feature が無効であることを
//! 例外の根拠にしている。Cargo.lock は全ターゲットの依存を 1 つにまとめて記録し、
//! 有効な optional 依存だけを載せるため、`private` が有効になると `aes-gcm` が
//! cookie 0.16.x の依存に現れる。それを検出したら失敗させ、例外の見直しを促す。
//! 例外は advisory ID 単位で効き、0.16 系以外の cookie の後退も隠すため、0.16 系以外は
//! 修正版（0.18.3 以上）であることも確かめる。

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

#[test]
fn rustsec_2026_0594_other_cookie_versions_are_patched() {
    let lock_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock");
    let lock = std::fs::read_to_string(&lock_path).expect("read servo-host/Cargo.lock");

    let versions: Vec<&str> = lock
        .split("[[package]]")
        .filter(|pkg| pkg.contains("\nname = \"cookie\"\n"))
        .filter_map(|pkg| pkg.split("\nversion = \"").nth(1)?.split('"').next())
        .collect();
    assert!(
        !versions.is_empty(),
        "no cookie package found in Cargo.lock"
    );
    for v in versions {
        if v.starts_with("0.16.") {
            continue;
        }
        let parts: Vec<u64> = v
            .split('.')
            .map(|p| p.parse().expect("numeric version"))
            .collect();
        assert!(
            parts >= vec![0, 18, 3],
            "cookie {v} is affected by RUSTSEC-2026-0594 but hidden by the ignore for 0.16.x; \
             update it to 0.18.3 or later"
        );
    }
}
