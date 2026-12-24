use std::path::Path;

use tree_sitter::{Node, Parser};

// Only unwrap the shell launcher for display. Approval prompts use the original command.
fn shell_script(command: &str) -> Option<String> {
    let mut args = shell_words::split(command).ok()?;
    let [shell, flag, _] = args.as_slice() else {
        return None;
    };
    let name = Path::new(shell).file_name()?.to_str()?;
    if matches!(name, "sh" | "bash" | "zsh" | "dash" | "ksh")
        && matches!(flag.as_str(), "-c" | "-lc")
    {
        args.pop()
    } else {
        None
    }
}

pub(super) fn running_lines(command: &str) -> Vec<String> {
    let script = shell_script(command);
    let script = script.as_deref().unwrap_or(command);
    let mut parser = Parser::new();
    let mut lines = Vec::new();
    if parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .is_ok()
        && let Some(tree) = parser.parse(script, None)
        && !tree.root_node().has_error()
    {
        collect_commands(tree.root_node(), script, &mut lines);
    }
    if lines.is_empty() {
        lines.push(format!("Running {script}"));
    }
    lines
}

fn collect_commands(node: Node<'_>, script: &str, lines: &mut Vec<String>) {
    // Only descend through top-level sequences and &&/|| lists. A pipeline,
    // substitution, loop or quoted argument belongs to its enclosing command.
    match node.kind() {
        "program" | "list" => {
            for child in node.named_children(&mut node.walk()) {
                collect_commands(child, script, lines);
            }
        }
        "comment" => {}
        _ => lines.push(format!("Running {}", &script[node.byte_range()])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_shell_lists_but_keeps_pipelines_and_quoted_separators() {
        assert_eq!(
            running_lines(
                r#"/bin/zsh -lc "rg -n 'fn a' src; rg 'xxss|XXSS' src; ls target/debug/deps | wc -l""#
            ),
            [
                "Running rg -n 'fn a' src",
                "Running rg 'xxss|XXSS' src",
                "Running ls target/debug/deps | wc -l"
            ]
        );
        assert_eq!(
            running_lines(
                r#"/bin/bash -c 'echo "a;b && c" && cargo test || echo failed
pwd'"#
            ),
            [
                r#"Running echo "a;b && c""#,
                "Running cargo test",
                "Running echo failed",
                "Running pwd"
            ]
        );
    }

    #[test]
    fn keeps_nested_scripts_and_unparsed_input_intact() {
        assert_eq!(
            running_lines(r#"echo "$(date; pwd)"; echo a\;b"#),
            [r#"Running echo "$(date; pwd)""#, r"Running echo a\;b"]
        );
        assert_eq!(running_lines("echo 'x;y"), ["Running echo 'x;y"]);
    }
}
