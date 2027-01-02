use immortalctl::cli::{
    self,
    actions::{self, Action},
};

fn main() -> std::process::ExitCode {
    let action = match cli::start() {
        Ok(action) => action,
        Err(error) => return error.report(),
    };

    let result = match action {
        Action::Control(action) => actions::control::execute(&action),
    };

    cli::finish(result)
}
