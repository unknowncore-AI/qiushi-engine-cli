use std::process::Command;

pub fn cli() -> Command {
    let executable = option_env!("CARGO_BIN_EXE_origo")
        .or(option_env!("CARGO_BIN_EXE_aros"))
        .expect("Cargo must build the CLI for integration tests");
    Command::new(executable)
}
