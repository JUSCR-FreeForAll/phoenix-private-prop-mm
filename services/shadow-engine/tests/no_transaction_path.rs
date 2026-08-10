//! PRD §14.7 shadow acceptance #5: prove the shadow build contains no live
//! transaction-submission adapter — structurally, in the dependency graph,
//! not via a runtime flag.

use std::process::Command;

/// Crates that can construct, sign, or submit Solana transactions. None may
/// appear anywhere in shadow-engine's resolved dependency tree.
const FORBIDDEN: &[&str] = &[
    "solana-rpc-client",
    "solana-transaction",
    "solana-keypair",
    "solana-signer",
    "solana-client",
    "solana-quic-client",
    "solana-tpu-client",
    "solana-instruction",
    "solana-message",
];

#[test]
fn dependency_graph_has_no_transaction_capability() {
    let out = Command::new(env!("CARGO"))
        .args(["tree", "-p", "shadow-engine", "--edges", "normal"])
        .output()
        .expect("cargo tree");
    assert!(out.status.success(), "cargo tree failed");
    let tree = String::from_utf8_lossy(&out.stdout);
    for banned in FORBIDDEN {
        // Match crate names exactly (avoid `solana-transaction-status`-style
        // prefixes tripping other crates: check the " name v" form).
        let needle = format!("{banned} v");
        assert!(
            !tree.contains(&needle),
            "forbidden crate `{banned}` found in shadow-engine dependency tree:\n{tree}"
        );
    }
}

#[test]
fn sources_never_send_or_sign() {
    let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut checked = 0;
    for entry in walk(&src_dir) {
        let text = std::fs::read_to_string(&entry).unwrap();
        let lower = text.to_lowercase();
        for banned in [
            "send_transaction",
            "send_and_confirm",
            "sign_message",
            "try_sign",
        ] {
            assert!(
                !lower.contains(banned),
                "`{banned}` appears in {}",
                entry.display()
            );
        }
        checked += 1;
    }
    assert!(checked > 0);
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
    out
}
