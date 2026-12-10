//! Slash commands, backed by skills and enabled MCP servers.
//!
//! A command is not a new concept — it is a named thing invoked from the
//! composer. `/plan` means "run a personal skill against what I typed next",
//! so a new skill command is a markdown file rather than a code change.
//! `/haiku` means "use that MCP server for this request", so a new server
//! command is an enabled `[mcp.<id>]` entry.
//!
//! Parsing is deliberately narrow. Commands are whitespace-delimited tokens,
//! and only `[a-z0-9-_]` is accepted, because paths, regexes, and URLs must
//! survive untouched. The composer can therefore combine several commands in
//! one draft without treating an embedded slash as an invocation.

use std::collections::BTreeMap;

use crate::config::McpServerConfig;
use crate::mcp::McpCatalog;
use crate::skills::SkillSet;

/// A leading `/token` split off the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand<'a> {
    pub name: &'a str,
    /// Whatever followed the token, trimmed. Often empty.
    pub rest: &'a str,
}

/// Split a leading `/token` off `input`.
///
/// `None` for anything that is not a command, which includes the escape form:
/// a message starting `//` is a literal slash, because sooner or later someone
/// starts a message with a path.
pub fn parse_command(input: &str) -> Option<ParsedCommand<'_>> {
    let trimmed = input.trim_start();
    let after_slash = trimmed.strip_prefix('/')?;

    // `//foo` is an escape, not a command named `/foo`.
    if after_slash.starts_with('/') {
        return None;
    }

    let end = after_slash
        .find(|c: char| !is_name_char(c))
        .unwrap_or(after_slash.len());
    let name = &after_slash[..end];
    if name.is_empty() {
        return None;
    }

    Some(ParsedCommand {
        name,
        rest: after_slash[end..].trim(),
    })
}

/// Strip the `//` escape so the model sees the single slash the user meant.
pub fn unescape(input: &str) -> String {
    let trimmed = input.trim_start();
    match trimmed.strip_prefix("//") {
        Some(rest) => format!("/{rest}"),
        None => input.to_string(),
    }
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// A side question is a complete leading token, never a path or an inline
/// mention of the command. An empty question enters the mode without a turn.
pub fn btw_question(input: &str) -> Option<&str> {
    let trimmed = input.trim_start();
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    trimmed[..end]
        .eq_ignore_ascii_case("/btw")
        .then(|| trimmed[end..].trim())
}

/// Parsed `/goal` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalCommand<'a> {
    Status,
    Clear,
    Pause,
    Resume,
    Set(&'a str),
}

/// Parse a leading `/goal` command (`//goal` and `/goal/path` stay literal).
pub fn parse_goal_command(input: &str) -> Option<GoalCommand<'_>> {
    let trimmed = input.trim_start();
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    if !trimmed[..end].eq_ignore_ascii_case("/goal") {
        return None;
    }
    let rest = trimmed[end..].trim();
    if rest.is_empty() {
        return Some(GoalCommand::Status);
    }
    if rest.eq_ignore_ascii_case("clear") {
        return Some(GoalCommand::Clear);
    }
    if rest.eq_ignore_ascii_case("pause") {
        return Some(GoalCommand::Pause);
    }
    if rest.eq_ignore_ascii_case("resume") {
        return Some(GoalCommand::Resume);
    }
    Some(GoalCommand::Set(rest))
}

/// Marker emitted by the model when the active `/goal` criteria are satisfied.
pub const GOAL_MET_MARKER: &str = "[GOAL_MET]";
/// Marker emitted by the model when the active `/goal` is genuinely blocked on user action.
pub const GOAL_BLOCKED_MARKER: &str = "[GOAL_BLOCKED]";

/// Frame a prompt with the active `/goal` contract so both native and CLI-owned
/// providers follow the same completion criteria.
pub fn frame_goal_prompt(criteria: &str, prompt: &str) -> String {
    format!(
        "# Active goal\n\n\
         Criteria: {criteria}\n\n\
         Work until every requirement of this goal is met. End your final response with \
         `{GOAL_MET_MARKER}` when all criteria are met, or `{GOAL_BLOCKED_MARKER}` if you are \
         blocked on a required user decision.\n\n\
         ---\n\n\
         {prompt}"
    )
}

/// True when `id` can be typed as `/id`.
pub fn is_command_name(id: &str) -> bool {
    !id.is_empty() && id.chars().all(is_name_char)
}

/// An enabled MCP server that can be invoked as `/id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSlash {
    pub id: String,
    pub description: String,
    pub tools: Vec<String>,
}

/// What the composer lists for one `/` match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashKind {
    Skill,
    Mcp,
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub kind: SlashKind,
}

/// Enabled MCP servers whose ids are legal slash tokens.
pub fn mcp_slashes(
    servers: &BTreeMap<String, McpServerConfig>,
    catalog: &McpCatalog,
) -> Vec<McpSlash> {
    servers
        .iter()
        .filter(|(id, config)| config.enabled && is_command_name(id))
        .map(|(id, _)| {
            let tools = catalog
                .servers
                .get(id)
                .map(|entry| {
                    entry
                        .tools
                        .iter()
                        .map(|tool| tool.name.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            McpSlash {
                id: id.clone(),
                description: format!("Use the {id} MCP server"),
                tools,
            }
        })
        .collect()
}

/// Built-in names that are not skills or MCP servers. A skill named `model`
/// would steal `/model` from the picker, so reserved names win here.
const BUILTIN_COMMANDS: &[(&str, &str)] = &[
    ("btw", "Ask in a temporary side conversation"),
    ("goal", "Keep working until acceptance criteria are met"),
    ("model", "Switch model or provider"),
];

fn is_reserved_command(name: &str) -> bool {
    BUILTIN_COMMANDS
        .iter()
        .any(|(reserved, _)| reserved.eq_ignore_ascii_case(name))
}

/// Skills first on a name clash with MCP. Reserved builtins beat both.
pub fn list_slash_commands(skills: &SkillSet, mcp: &[McpSlash]) -> Vec<SlashCommand> {
    let mut commands: Vec<SlashCommand> = BUILTIN_COMMANDS
        .iter()
        .map(|(name, description)| SlashCommand {
            name: (*name).to_string(),
            description: (*description).to_string(),
            kind: SlashKind::Builtin,
        })
        .collect();
    for (name, description) in skills.command_names() {
        if is_reserved_command(&name) {
            continue;
        }
        commands.push(SlashCommand {
            name,
            description,
            kind: SlashKind::Skill,
        });
    }
    for server in mcp {
        if is_reserved_command(&server.id) {
            continue;
        }
        let taken = commands
            .iter()
            .any(|command| command.name.eq_ignore_ascii_case(&server.id));
        if taken {
            continue;
        }
        commands.push(SlashCommand {
            name: server.id.clone(),
            description: server.description.clone(),
            kind: SlashKind::Mcp,
        });
    }
    commands.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    commands
}

fn lookup_mcp<'a>(mcp: &'a [McpSlash], typed: &str) -> Option<&'a McpSlash> {
    mcp.iter()
        .find(|server| server.id.eq_ignore_ascii_case(typed))
}

/// What a command expands to, and what the transcript should show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expansion {
    /// Sent to the model.
    pub prompt: String,
    /// Shown in the transcript and used for the thread title — the text as
    /// typed. Storing the expansion instead would make every `/plan` chat look
    /// identical in the sidebar and bloat persisted history.
    pub display: String,
    /// `Some` when one or more commands were recognised and applied. Multiple
    /// names are joined with ` + ` for the transcript metadata.
    pub command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandToken {
    name: String,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedCommand {
    token: CommandToken,
    name: String,
    body: String,
}

/// Find whitespace-delimited `/token`s anywhere in a draft.
fn command_tokens(input: &str) -> Vec<CommandToken> {
    let mut tokens = Vec::new();

    for (start, character) in input.char_indices() {
        if character != '/' {
            continue;
        }

        let preceded_by_whitespace = input[..start]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);
        if !preceded_by_whitespace {
            continue;
        }

        let Some(after_slash) = input[start + 1..].chars().next() else {
            continue;
        };
        if after_slash == '/' {
            continue;
        }

        let name_start = start + 1;
        let mut end = name_start;
        for (offset, character) in input[name_start..].char_indices() {
            if !is_name_char(character) {
                break;
            }
            end = name_start + offset + character.len_utf8();
        }
        if end == name_start {
            continue;
        }

        let followed_by_whitespace = input[end..].chars().next().is_none_or(char::is_whitespace);
        if !followed_by_whitespace {
            continue;
        }

        tokens.push(CommandToken {
            name: input[name_start..end].to_string(),
            start,
            end,
        });
    }

    tokens
}

fn command_removal_end(input: &str, end: usize) -> usize {
    input[end..]
        .char_indices()
        .next()
        .filter(|(_, character)| character.is_whitespace())
        .map_or(end, |(offset, character)| {
            end + offset + character.len_utf8()
        })
}

/// Remove only recognised command tokens, keeping all other user text.
fn remove_resolved_commands(input: &str, commands: &[ResolvedCommand]) -> String {
    let mut rest = input.to_string();
    for command in commands.iter().rev() {
        let end = command_removal_end(input, command.token.end);
        rest.replace_range(command.token.start..end, "");
    }
    rest
}

/// Expand every recognised command against the available skills and MCP
/// servers, regardless of where the token appears in the draft.
///
/// An unrecognised `/token` is passed through unchanged rather than rejected: a
/// typo should not swallow the message, and the model can say it did not
/// understand far more usefully than an error dialog can. A skill with the
/// same name as an MCP server wins, because `/plan` is already a skill.
pub fn expand(input: &str, skills: &SkillSet, mcp: &[McpSlash]) -> Expansion {
    let mut resolved = Vec::new();
    for token in command_tokens(input) {
        // Reserved names are UI actions, not skills. A file named `model`
        // must not steal `/model` from the picker.
        if is_reserved_command(&token.name) {
            continue;
        }

        if let Some(skill) = skills.command(&token.name) {
            resolved.push(ResolvedCommand {
                token,
                name: skill.name.clone(),
                body: skill.body.clone(),
            });
            continue;
        }

        if let Some(server) = lookup_mcp(mcp, &token.name) {
            resolved.push(ResolvedCommand {
                name: server.id.clone(),
                body: compose_mcp(&server.id, &server.tools, ""),
                token,
            });
        }
    }

    if resolved.is_empty() {
        return Expansion {
            prompt: unescape(input),
            display: input.to_string(),
            command: None,
        };
    }

    let mut prompt = unescape(&remove_resolved_commands(input, &resolved))
        .trim()
        .to_string();
    for command in resolved.iter().rev() {
        prompt = compose(&command.body, &prompt);
    }

    let command = resolved
        .iter()
        .map(|command| command.name.as_str())
        .collect::<Vec<_>>()
        .join(" + ");
    Expansion {
        prompt,
        display: input.to_string(),
        command: Some(command),
    }
}

/// Expand `input` as if the skill `name` had been invoked on it.
///
/// This is how a *mode* applies a skill: Plan mode runs the `plan` skill over
/// whatever was typed, without anyone typing `/plan`. The whole message becomes
/// the argument, and `display` stays exactly what was typed — writing a `/plan`
/// prefix into the transcript would attribute words to the user they never
/// wrote.
///
/// A missing skill passes the message through untouched, for the same reason an
/// unknown `/token` does: absent config must not swallow what someone said.
pub fn expand_as(input: &str, skills: &SkillSet, name: &str) -> Expansion {
    let unescaped = unescape(input);
    let Some(skill) = skills.command(name) else {
        return Expansion {
            prompt: unescaped,
            display: input.to_string(),
            command: None,
        };
    };

    Expansion {
        prompt: compose(&skill.body, unescaped.trim()),
        display: input.to_string(),
        command: Some(skill.name.clone()),
    }
}

/// Put the skill body above the user's words, so the freshest instruction the
/// model reads is what was actually asked for.
fn compose(body: &str, rest: &str) -> String {
    let body = body.trim();
    if rest.is_empty() {
        body.to_string()
    } else {
        format!("{body}\n\n---\n\n{rest}")
    }
}

fn compose_mcp(id: &str, tools: &[String], rest: &str) -> String {
    let mut body = format!(
        "Use the `{id}` MCP server for this request. Call its tools rather than guessing or saying you cannot see it."
    );
    if !tools.is_empty() {
        let listed = tools
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        body.push_str("\nTools: ");
        body.push_str(&listed);
    }
    compose(&body, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::parse_skill_markdown;
    use std::path::Path;

    fn skills_with(name: &str, body: &str) -> SkillSet {
        let mut set = SkillSet::default();
        let markdown =
            format!("---\nname: {name}\ndescription: does {name} things\n---\n\n{body}\n");
        let skill =
            parse_skill_markdown(&markdown, Path::new(&format!("/x/{name}/SKILL.md"))).unwrap();
        set.insert(skill);
        set
    }

    #[test]
    fn parses_a_bare_command() {
        let parsed = parse_command("/plan").unwrap();
        assert_eq!(parsed.name, "plan");
        assert_eq!(parsed.rest, "");
    }

    #[test]
    fn parses_a_command_with_arguments() {
        let parsed = parse_command("/plan add a health endpoint").unwrap();
        assert_eq!(parsed.name, "plan");
        assert_eq!(parsed.rest, "add a health endpoint");
    }

    #[test]
    fn leading_whitespace_is_tolerated() {
        assert_eq!(parse_command("   /plan x").unwrap().name, "plan");
    }

    #[test]
    fn a_slash_that_is_not_at_the_start_is_not_a_command() {
        assert_eq!(parse_command("look at /plan for me"), None);
        assert_eq!(parse_command("what about a/b"), None);
    }

    #[test]
    fn double_slash_escapes_to_a_literal() {
        assert_eq!(parse_command("//not-a-command"), None);
        assert_eq!(unescape("//usr/local/bin"), "/usr/local/bin");
        // Only the escape form is rewritten.
        assert_eq!(unescape("plain text"), "plain text");
    }

    #[test]
    fn a_bare_slash_is_not_a_command() {
        assert_eq!(parse_command("/"), None);
        assert_eq!(parse_command("/ "), None);
    }

    #[test]
    fn a_path_typed_first_is_left_alone() {
        // The single-slash path case cannot be distinguished from a command by
        // shape, so it resolves by lookup: no such skill, passed through.
        let skills = skills_with("plan", "Make a plan.");
        let out = expand("/etc/hosts is wrong", &skills, &[]);
        assert_eq!(out.prompt, "/etc/hosts is wrong");
        assert_eq!(out.command, None);
    }

    #[test]
    fn expands_a_known_command_into_the_skill_body() {
        let skills = skills_with("plan", "Research first, then write a plan.");
        let out = expand("/plan add auth", &skills, &[]);
        assert_eq!(out.command.as_deref(), Some("plan"));
        assert!(out.prompt.starts_with("Research first, then write a plan."));
        // The user's words come last so they are the freshest instruction.
        assert!(
            out.prompt.trim_end().ends_with("add auth"),
            "{}",
            out.prompt
        );
        // The transcript keeps what was typed, not the expansion.
        assert_eq!(out.display, "/plan add auth");
    }

    #[test]
    fn expands_multiple_known_commands_anywhere_in_the_draft() {
        let mut skills = skills_with("plan", "Research first, then write a plan.");
        let review = parse_skill_markdown(
            "---\nname: review\ndescription: does review things\n---\n\nReview the result.\n",
            Path::new("/x/review/SKILL.md"),
        )
        .unwrap();
        skills.insert(review);

        let out = expand("first /plan /review inspect this", &skills, &[]);

        assert_eq!(out.command.as_deref(), Some("plan + review"));
        assert!(out.prompt.starts_with("Research first, then write a plan."));
        assert!(out.prompt.contains("Review the result."));
        assert!(out.prompt.trim_end().ends_with("first inspect this"));
        assert!(!out.prompt.contains("/plan"));
        assert!(!out.prompt.contains("/review"));
        assert_eq!(out.display, "first /plan /review inspect this");
    }

    #[test]
    fn a_bare_command_expands_to_just_the_body() {
        let skills = skills_with("plan", "Research first.");
        let out = expand("/plan", &skills, &[]);
        assert_eq!(out.prompt, "Research first.");
        assert!(!out.prompt.contains("---"), "no empty argument separator");
    }

    #[test]
    fn an_unknown_command_is_sent_as_typed() {
        let skills = skills_with("plan", "body");
        let out = expand("/paln add auth", &skills, &[]);
        assert_eq!(
            out.prompt, "/paln add auth",
            "a typo must not eat the message"
        );
        assert_eq!(out.command, None);
    }

    #[test]
    fn a_mode_applies_a_skill_to_a_message_with_no_slash() {
        let skills = skills_with("plan", "Research first, then write a plan.");
        let out = expand_as("make this project better", &skills, "plan");
        assert_eq!(out.command.as_deref(), Some("plan"));
        assert!(out.prompt.starts_with("Research first, then write a plan."));
        assert!(out.prompt.trim_end().ends_with("make this project better"));
    }

    #[test]
    fn a_mode_does_not_rewrite_what_the_transcript_shows() {
        let skills = skills_with("plan", "body");
        let out = expand_as("make this project better", &skills, "plan");
        // The user did not type a slash, so the transcript must not grow one.
        assert_eq!(out.display, "make this project better");
    }

    #[test]
    fn a_mode_whose_skill_is_missing_sends_the_message_as_typed() {
        let skills = skills_with("other", "body");
        let out = expand_as("make this project better", &skills, "plan");
        assert_eq!(out.prompt, "make this project better");
        assert_eq!(out.command, None, "no skill means no document to frame");
    }

    #[test]
    fn a_mode_still_honours_the_escape() {
        let skills = skills_with("plan", "body");
        let out = expand_as("//usr/local/bin is wrong", &skills, "plan");
        assert!(
            out.prompt.trim_end().ends_with("/usr/local/bin is wrong"),
            "{}",
            out.prompt
        );
    }

    #[test]
    fn a_bare_message_under_a_mode_is_just_the_body() {
        let skills = skills_with("plan", "Research first.");
        let out = expand_as("   ", &skills, "plan");
        assert_eq!(out.prompt, "Research first.");
        assert!(!out.prompt.contains("---"), "no empty argument separator");
    }

    #[test]
    fn ordinary_messages_are_untouched() {
        let skills = skills_with("plan", "body");
        let out = expand("just fix the bug", &skills, &[]);
        assert_eq!(out.prompt, "just fix the bug");
        assert_eq!(out.display, "just fix the bug");
        assert_eq!(out.command, None);
    }

    fn haiku_mcp() -> McpSlash {
        McpSlash {
            id: "Haiku".into(),
            description: "Use the Haiku MCP server".into(),
            tools: vec!["manifest".into()],
        }
    }

    #[test]
    fn expands_an_mcp_server_into_a_use_this_server_prompt() {
        let skills = SkillSet::default();
        let out = expand("/haiku write a verse", &skills, &[haiku_mcp()]);
        assert_eq!(out.command.as_deref(), Some("Haiku"));
        assert_eq!(out.display, "/haiku write a verse");
        assert!(
            out.prompt.contains("Use the `Haiku` MCP server"),
            "{}",
            out.prompt
        );
        assert!(out.prompt.contains("`manifest`"), "{}", out.prompt);
        assert!(
            out.prompt.trim_end().ends_with("write a verse"),
            "{}",
            out.prompt
        );
    }

    #[test]
    fn a_bare_mcp_command_has_no_empty_separator() {
        let skills = SkillSet::default();
        let out = expand("/Haiku", &skills, &[haiku_mcp()]);
        assert_eq!(out.command.as_deref(), Some("Haiku"));
        assert!(!out.prompt.contains("---"), "{}", out.prompt);
    }

    #[test]
    fn a_skill_wins_when_an_mcp_server_shares_its_name() {
        let skills = skills_with("haiku", "Write a poem.");
        let out = expand("/haiku now", &skills, &[haiku_mcp()]);
        assert_eq!(out.command.as_deref(), Some("haiku"));
        assert!(out.prompt.starts_with("Write a poem."));
        assert!(!out.prompt.contains("MCP server"), "{}", out.prompt);
    }

    #[test]
    fn slash_list_skips_mcp_names_that_collide_with_skills() {
        let skills = skills_with("haiku", "Write a poem.");
        let listed = list_slash_commands(&skills, &[haiku_mcp()]);
        assert!(listed
            .iter()
            .any(|command| { command.name == "haiku" && command.kind == SlashKind::Skill }));
        assert!(!listed.iter().any(|command| command.kind == SlashKind::Mcp));
    }

    #[test]
    fn reserved_model_command_beats_a_skill_of_the_same_name() {
        let skills = skills_with("model", "Pick a model.");
        let listed = list_slash_commands(&skills, &[]);
        assert!(listed
            .iter()
            .any(|command| { command.name == "model" && command.kind == SlashKind::Builtin }));
        assert!(!listed
            .iter()
            .any(|command| { command.name == "model" && command.kind == SlashKind::Skill }));
        let out = expand("/model", &skills, &[]);
        assert_eq!(out.command, None);
        assert_eq!(out.prompt, "/model");
    }

    #[test]
    fn btw_is_reserved_and_only_a_complete_leading_token_opens_it() {
        let skills = skills_with("btw", "This must not run.");
        let mcp = McpSlash {
            id: "BTW".into(),
            description: "server".into(),
            tools: vec![],
        };
        let listed = list_slash_commands(&skills, &[mcp]);
        let commands: Vec<_> = listed
            .iter()
            .filter(|c| c.name.eq_ignore_ascii_case("btw"))
            .collect();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].kind, SlashKind::Builtin);
        assert_eq!(expand("/btw question", &skills, &[]).command, None);
        assert_eq!(btw_question("  /BTW\nwhy?  "), Some("why?"));
        assert_eq!(btw_question("/btw"), Some(""));
        for literal in ["//btw", "/btw/file", "/btw-next", "explain /btw", "/btw?"] {
            assert_eq!(btw_question(literal), None, "{literal}");
        }
    }

    #[test]
    fn goal_is_reserved_and_parses_subcommands_cleanly() {
        let skills = skills_with("goal", "Must not shadow builtin /goal.");
        let listed = list_slash_commands(&skills, &[]);
        let goals: Vec<_> = listed
            .iter()
            .filter(|c| c.name.eq_ignore_ascii_case("goal"))
            .collect();
        assert_eq!(goals.len(), 1);
        assert_eq!(goals[0].kind, SlashKind::Builtin);

        assert_eq!(parse_goal_command("/goal"), Some(GoalCommand::Status));
        assert_eq!(
            parse_goal_command("  /GOAL clear "),
            Some(GoalCommand::Clear)
        );
        assert_eq!(parse_goal_command("/goal pause"), Some(GoalCommand::Pause));
        assert_eq!(
            parse_goal_command("/goal resume"),
            Some(GoalCommand::Resume)
        );
        assert_eq!(
            parse_goal_command("/goal all unit tests pass"),
            Some(GoalCommand::Set("all unit tests pass"))
        );
        for literal in ["//goal", "/goal/path", "/goals", "run /goal now"] {
            assert_eq!(parse_goal_command(literal), None, "{literal}");
        }
    }

    /// The goal states the criteria and the markers; it does not order extra
    /// verification on top of them.
    #[test]
    fn goal_framing_states_criteria_and_markers_without_a_verification_order() {
        let framed = frame_goal_prompt("all unit tests pass", "Fix the parser");
        assert!(framed.contains("Criteria: all unit tests pass"));
        assert!(framed.contains(GOAL_MET_MARKER));
        assert!(framed.contains(GOAL_BLOCKED_MARKER));
        assert!(framed.ends_with("Fix the parser"));
        assert!(!framed.contains("verify with tools"));
        assert!(!framed.contains("demonstrably"));
    }

    #[test]
    fn slash_list_includes_enabled_mcp_servers() {
        let listed = list_slash_commands(&SkillSet::default(), &[haiku_mcp()]);
        assert!(listed
            .iter()
            .any(|command| { command.name == "Haiku" && command.kind == SlashKind::Mcp }));
        assert!(listed
            .iter()
            .any(|command| { command.name == "model" && command.kind == SlashKind::Builtin }));
    }

    #[test]
    fn mcp_slashes_skip_disabled_servers() {
        use crate::config::McpServerConfig;
        use crate::mcp::McpCatalog;

        fn server(enabled: bool) -> McpServerConfig {
            McpServerConfig {
                command: "npx".into(),
                args: Vec::new(),
                url: None,
                headers: BTreeMap::new(),
                header_credentials: BTreeMap::new(),
                env_vars: Vec::new(),
                enabled,
                timeout_secs: 30,
            }
        }

        let mut servers = BTreeMap::new();
        servers.insert("Haiku".into(), server(true));
        servers.insert("off".into(), server(false));
        let listed = mcp_slashes(&servers, &McpCatalog::default());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "Haiku");
    }
}
