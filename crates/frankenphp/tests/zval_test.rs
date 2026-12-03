//! Port of upstream `zval_test.go` and the seed corpus of
//! FuzzPersistZvalRoundtrip: the persistent zval helpers of `zval.h`,
//! exercised through the `frankenphp_test_persist_roundtrip()` test hook.

mod common;

use common::{TestOptions, run_test};

#[test]
fn persistent_zval_roundtrip() {
    run_test(TestOptions::default().parallel(1), |h, _| async move {
        let out = h.get("http://example.com/persist-roundtrip.php").await.body;
        assert!(!out.contains("SKIP"), "the test hooks must be compiled in:\n{out}");
        assert!(!out.contains("FAIL"), "persist-roundtrip.php reported a failure:\n{out}");
        for expected in ["OK null", "OK enum active", "OK stdClass rejected", "OK resource rejected", "OK nested stdClass rejected"] {
            assert!(out.contains(expected), "missing {expected}:\n{out}");
        }
    });
}

#[test]
fn persistent_zval_roundtrip_fuzz_seeds() {
    run_test(TestOptions::default().parallel(1), |h, _| async move {
        for (depth, width) in [(0, 1), (1, 1), (10, 2), (100, 1), (1000, 1), (-1, -1)] {
            let resp = h
                .get(&format!("http://example.com/fuzz-persist-roundtrip.php?depth={depth}&width={width}"))
                .await;
            assert_eq!(resp.status, http::StatusCode::OK, "depth={depth} width={width}");
            assert!(!resp.body.contains("MISMATCH"), "roundtrip changed the value for depth={depth} width={width}");
        }
    });
}
