//! Scenario files: replayed stream-json lines plus `@` directives.

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Line { text: String, terminated: bool },
    WaitFile(String),
    Gate(String),
    AuthStatus(i32),
    Result401,
    Ask { tool: String, arguments: String },
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn marker(prompt: &str) -> Option<&str> {
    let (_, tail) = prompt.split_once("[[fake:")?;
    let (name, _) = tail.split_once("]]")?;
    valid_name(name).then_some(name)
}

pub(crate) fn parse(text: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for raw in text.split_inclusive('\n') {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some(directive) = line.strip_prefix('@') else {
            steps.push(Step::Line {
                text: raw.trim_end_matches('\n').to_owned(),
                terminated: raw.ends_with('\n'),
            });
            continue;
        };
        steps.push(directive_step(directive)?);
    }
    Ok(steps)
}

fn directive_step(directive: &str) -> Result<Step, String> {
    let (name, rest) = directive
        .split_once(char::is_whitespace)
        .map_or((directive, ""), |(name, rest)| (name, rest.trim()));
    match name {
        "wait-file" if !rest.is_empty() => Ok(Step::WaitFile(rest.to_owned())),
        "gate" if valid_name(rest) => Ok(Step::Gate(rest.to_owned())),
        "auth-status" => rest
            .strip_prefix("exit=")
            .and_then(|code| code.parse().ok())
            .map(Step::AuthStatus)
            .ok_or_else(|| "@auth-status needs exit=N".to_owned()),
        "result-401" if rest.is_empty() => Ok(Step::Result401),
        "ask" => {
            let (tool, arguments) = rest
                .split_once(char::is_whitespace)
                .map_or((rest, "{}"), |(tool, args)| (tool, args.trim()));
            if valid_name(tool) {
                Ok(Step::Ask {
                    tool: tool.to_owned(),
                    arguments: arguments.to_owned(),
                })
            } else {
                Err("@ask needs a tool name".to_owned())
            }
        }
        _ => Err(format!("unknown directive '@{name}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::{Step, marker, parse};

    #[test]
    fn directives_and_replay_lines_parse_and_a_bad_directive_is_refused() {
        let steps = parse("{\"type\":\"x\"}\n@gate hold\n@auth-status exit=1\n@ask ask_wait {\"ask_id\":\"a\"}\n@result-401\n{\"cut")
            .expect("parse");
        assert_eq!(steps.len(), 6);
        assert_eq!(steps.get(1), Some(&Step::Gate("hold".to_owned())));
        assert_eq!(steps.get(2), Some(&Step::AuthStatus(1)));
        assert_eq!(
            steps.last(),
            Some(&Step::Line {
                text: "{\"cut".to_owned(),
                terminated: false
            })
        );
        assert!(parse("@nope\n").is_err());
    }

    #[test]
    fn the_marker_names_a_scenario_only_when_it_is_a_safe_name() {
        assert_eq!(marker("go [[fake:ask]] now"), Some("ask"));
        assert_eq!(marker("[[fake:../etc/passwd]]"), None);
        assert_eq!(marker("no marker"), None);
    }
}
