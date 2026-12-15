//! Headless Memoryx server for the web app. Configure with environment
//! variables (see docs in src/server/mod.rs).

fn main() {
    if let Err(err) = llm_wiki_lib::server_main() {
        eprintln!("llm-wiki-server: {err}");
        std::process::exit(1);
    }
}
