use std::path::PathBuf;

use agent_protocol::envelope::Envelope;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut home: Option<PathBuf> = std::env::var("MAA_HOME").ok().map(PathBuf::from);
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--home" => { if i + 1 < args.len() { home = Some(PathBuf::from(&args[i + 1])); i += 1; } }
            "--version" => { println!("{}", env!("CARGO_PKG_VERSION")); return; }
            _ => {}
        }
        i += 1;
    }
    let home = home.unwrap_or_else(agentd::default_home);
    if let Err(e) = agentd::run(&home) {
        eprintln!("{}", serde_json::to_string(&Envelope::err(e)).unwrap_or_default());
        std::process::exit(1);
    }
}
