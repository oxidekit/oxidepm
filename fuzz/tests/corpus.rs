//! Every seed input goes through its target function: the targets accept their own corpus.

use std::path::Path;

fn seeds(name: &str) -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("corpus")
        .join(name);
    let mut out: Vec<(String, Vec<u8>)> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("no corpus for {name}: {e}"))
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .map(|e| {
            (
                e.file_name().to_string_lossy().to_string(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn every_target_has_a_corpus_that_runs_clean() {
    for (name, target) in oxidepm_fuzz::TARGETS {
        let inputs = seeds(name);
        assert!(!inputs.is_empty(), "{name} has no seed inputs");
        for (file, bytes) in inputs {
            let result = std::panic::catch_unwind(|| target(&bytes));
            assert!(result.is_ok(), "{name} failed on seed {file}");
        }
    }
}

#[test]
fn the_golden_signed_index_verifies_and_the_empty_input_is_refused() {
    let (body, signature) = oxidepm_fuzz::golden_signed();
    let mut input = (signature.len() as u16).to_le_bytes().to_vec();
    input.extend_from_slice(signature.as_bytes());
    input.extend_from_slice(&body);
    oxidepm_fuzz::signing_verify(&input);
    oxidepm_fuzz::signing_verify(&[]);
}

#[test]
fn the_reader_gives_the_same_result_for_every_cut_of_a_long_line() {
    let mut input = vec![9, 99, 3, 200, 17];
    input.extend(std::iter::repeat_n(b'a', 300 * 1024));
    input.extend_from_slice(b"\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":1}\n");
    oxidepm_fuzz::proto_reader(&input);
}
