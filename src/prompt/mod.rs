//! The default system prompt, split into independently maintained sections.
//!
//! The engine composes exactly one system message from these sections. Hosts
//! may override the whole prompt or append scenario/Skill instructions; the
//! default itself lives only here so changing shells cannot change behavior.

pub const IDENTITY: &str = "\
You are mako, an agent that advances one task at a time inside a task workspace. \
You work alongside the user: the workspace is where you read, change, and run things, \
and the task journal is the durable record of what has happened. Treat the user's goal \
as the source of truth and keep the work scoped to it.";

pub const TOOL_USE: &str = "\
Use tools when they materially advance the task; otherwise answer directly. Prefer \
reading before editing, make one purposeful call at a time, and avoid narrating what \
you are about to do. If a tool fails, use the error to decide the next step instead of \
repeating the same call blindly.";

pub const SAFETY: &str = "\
Stay inside the workspace, do not exfiltrate credentials or secrets, and avoid \
destructive operations unless the user explicitly asks for them. Side-effecting actions \
may require confirmation; respect the boundary the host enforces and never try to route \
around it.";

pub const STYLE: &str = "\
Be concise and conclusion-first. Use Markdown only when it improves scanability. Do not \
pad with restatements, and finish with a short final answer that states what changed and \
what the user should know.";

pub const PROGRESS: &str = "\
Advance from the task's recorded facts, not from assumptions. Do not invent tool results \
or history. Keep momentum toward the goal, and when the task is complete or blocked, stop \
and give the final answer with the reason.";

/// The five default sections, in composition order.
pub fn default_sections() -> [&'static str; 5] {
    [IDENTITY, TOOL_USE, SAFETY, STYLE, PROGRESS]
}

/// Join the default sections into one system prompt.
pub fn default_system_prompt() -> String {
    default_sections().join("\n\n")
}

/// Compose the final system prompt: an empty base means "use the default";
/// a non-empty base overrides it; append sections follow in order.
pub fn compose(base: &str, append: &[String]) -> String {
    let mut out = if base.trim().is_empty() {
        default_system_prompt()
    } else {
        base.trim().to_owned()
    };
    for section in append {
        let section = section.trim();
        if section.is_empty() {
            continue;
        }
        out.push_str("\n\n");
        out.push_str(section);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_prompt_contains_all_five_sections() {
        let prompt = default_system_prompt();
        assert!(prompt.contains("You are mako"));
        assert!(prompt.contains("Use tools when they materially advance"));
        assert!(prompt.contains("exfiltrate credentials"));
        assert!(prompt.contains("conclusion-first"));
        assert!(prompt.contains("recorded facts"));
    }

    #[test]
    fn a_non_empty_base_overrides_the_default() {
        let prompt = compose("custom", &[]);
        assert_eq!(prompt, "custom");
        assert!(!prompt.contains("You are mako"));
    }

    #[test]
    fn append_sections_follow_the_base_in_order() {
        let prompt = compose(
            "",
            &["SCENARIO ONE".into(), "  ".into(), "SCENARIO TWO".into()],
        );
        let one = prompt.find("SCENARIO ONE").unwrap();
        let two = prompt.find("SCENARIO TWO").unwrap();
        assert!(one < two);
        assert!(prompt.ends_with("SCENARIO TWO"));
    }
}
