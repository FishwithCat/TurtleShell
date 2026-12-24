//! Codex Core launches this sibling executable for code-mode tool calls.

use codex_code_mode_host::{DEFAULT_LISTEN_URL, run_main};

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    anyhow::ensure!(
        std::env::args_os()
            .skip(1)
            .eq(["--listen", DEFAULT_LISTEN_URL]),
        "Expected --listen {DEFAULT_LISTEN_URL}"
    );
    run_main(DEFAULT_LISTEN_URL).await
}
