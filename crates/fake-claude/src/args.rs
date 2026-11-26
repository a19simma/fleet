//! Command-line parsing for the subset of `claude` that fleetd runs.

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Version,
    AuthStatus,
    AuthLogin,
    Print(PrintArgs),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PrintArgs {
    pub(crate) prompt: String,
    pub(crate) resume: Option<String>,
    pub(crate) mcp_config: Option<String>,
}

const VALUE_FLAGS: [&str; 8] = [
    "--output-format",
    "--setting-sources",
    "--append-system-prompt",
    "--permission-mode",
    "--max-turns",
    "--max-budget-usd",
    "--resume",
    "--mcp-config",
];
const LIST_FLAGS: [&str; 2] = ["--allowedTools", "--disallowedTools"];
const SWITCH_FLAGS: [&str; 3] = [
    "--verbose",
    "--strict-mcp-config",
    "--dangerously-skip-permissions",
];

pub(crate) fn parse(args: &[String]) -> Result<Command, String> {
    match args {
        [flag] if flag == "--version" || flag == "-v" => Ok(Command::Version),
        [auth, sub] if auth == "auth" && sub == "status" => Ok(Command::AuthStatus),
        [auth, sub] if auth == "auth" && sub == "login" => Ok(Command::AuthLogin),
        [first, ..] if first == "auth" => Err("unknown auth command".to_owned()),
        _ => parse_print(args).map(Command::Print),
    }
}

fn parse_print(args: &[String]) -> Result<PrintArgs, String> {
    let mut prompt = None;
    let mut resume = None;
    let mut mcp_config = None;
    let mut format = None;
    let mut rest = args.iter().peekable();
    while let Some(flag) = rest.next() {
        let name = flag.as_str();
        if name == "-p" || name == "--print" {
            prompt = Some(rest.next().ok_or("-p needs a prompt")?.clone());
        } else if VALUE_FLAGS.contains(&name) {
            let value = rest
                .next()
                .ok_or_else(|| format!("{name} needs a value"))?
                .clone();
            match name {
                "--resume" => resume = Some(value),
                "--mcp-config" => mcp_config = Some(value),
                "--output-format" => format = Some(value),
                _ => {}
            }
        } else if LIST_FLAGS.contains(&name) {
            while rest.next_if(|next| !next.starts_with('-')).is_some() {}
        } else if !SWITCH_FLAGS.contains(&name) {
            return Err(format!("unknown option '{name}'"));
        }
    }
    if format.as_deref() != Some("stream-json") {
        return Err("--output-format stream-json is required".to_owned());
    }
    Ok(PrintArgs {
        prompt: prompt.ok_or("-p is required")?,
        resume,
        mcp_config,
    })
}

#[cfg(test)]
mod tests {
    use super::{Command, parse};

    fn argv(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn the_runner_argv_parses_with_variadic_tool_lists() {
        let parsed = parse(&argv(&[
            "-p",
            "do it",
            "--output-format",
            "stream-json",
            "--verbose",
            "--disallowedTools",
            "Edit",
            "Write",
            "--resume",
            "s1",
        ]));
        match parsed {
            Ok(Command::Print(print)) => {
                assert_eq!(print.prompt, "do it");
                assert_eq!(print.resume.as_deref(), Some("s1"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_unknown_flag_is_refused() {
        let parsed = parse(&argv(&[
            "-p",
            "x",
            "--output-format",
            "stream-json",
            "--bogus",
        ]));
        assert_eq!(parsed, Err("unknown option '--bogus'".to_owned()));
    }
}
