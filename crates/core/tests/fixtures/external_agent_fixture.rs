use std::env;
use std::io::{self, BufRead, Write};

fn send(line: &str) {
    println!("{line}");
    io::stdout().flush().expect("flush fixture response");
}

fn receive(reader: &mut impl BufRead) -> String {
    let mut line = String::new();
    assert!(reader.read_line(&mut line).expect("read fixture request") > 0);
    line
}

fn headless() {
    send(r#"{"type":"result","response":"worker ok"}"#);
}

fn delegation(prompt: &str) {
    if prompt.contains("independent Zest reviewer") {
        send(r#"{"type":"result","response":"{\"decision\":\"accepted\",\"summary\":\"fixture review passed\",\"findings\":[],\"checks\":[]}"}"#);
        return;
    }

    std::fs::write("delegated.txt", "fixture worker change\n").expect("write delegation fixture change");
    send(r#"{"type":"result","response":"{\"summary\":\"fixture worker changed delegated.txt\",\"changedFiles\":[\"delegated.txt\"],\"checksAttempted\":[],\"blockers\":[]}"}"#);
}

/// Like `delegation`, but the first `failures` reviewer runs answer prose
/// instead of a JSON verdict. `counter` is a file outside the worktrees that
/// counts reviewer runs across processes.
fn delegation_flaky_reviewer(counter: &str, failures: &str, prompt: &str) {
    if prompt.contains("independent Zest reviewer") {
        let runs = std::fs::read_to_string(counter)
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
            .unwrap_or(0)
            + 1;
        std::fs::write(counter, runs.to_string()).expect("count reviewer runs");
        if runs <= failures.parse::<u32>().expect("failure count") {
            send(r#"{"type":"result","response":"I looked at it and it seems fine overall."}"#);
            return;
        }
    }
    delegation(prompt);
}

/// A worker that adds a binary file, or with `large` a file over the
/// delegated-diff file limit.
fn delegation_file(kind: &str, prompt: &str) {
    if prompt.contains("independent Zest reviewer") {
        delegation(prompt);
        return;
    }
    match kind {
        "large" => std::fs::write("large.txt", vec![b'a'; 2_100_000]),
        _ => std::fs::write("image.bin", (0..=255u8).cycle().take(4096).collect::<Vec<u8>>()),
    }
    .expect("write fixture file");
    send(r#"{"type":"result","response":"{\"summary\":\"fixture worker added a file\",\"changedFiles\":[],\"checksAttempted\":[],\"blockers\":[]}"}"#);
}

/// A worker that rewrites line 7 of the project's `notes.txt`.
fn delegation_line7(prompt: &str) {
    if prompt.contains("independent Zest reviewer") {
        delegation(prompt);
        return;
    }
    let notes = std::fs::read_to_string("notes.txt").expect("read notes.txt");
    let mut lines: Vec<String> = notes.lines().map(str::to_string).collect();
    lines[6] = "worker line 7".into();
    std::fs::write("notes.txt", lines.join("
") + "
").expect("write notes.txt");
    send(r#"{"type":"result","response":"{\"summary\":\"fixture worker edited notes.txt\",\"changedFiles\":[\"notes.txt\"],\"checksAttempted\":[],\"blockers\":[]}"}"#);
}

/// A worker that starts a long-lived child of its own, then goes silent.
fn spawn_grandchild(pidfile: &str) {
    std::process::Command::new(env::current_exe().expect("fixture path"))
        .args(["sleeper", pidfile])
        .spawn()
        .expect("start the grandchild");
    std::thread::sleep(std::time::Duration::from_secs(300));
}

/// Record this process id, then sleep.
fn sleeper(pidfile: &str) {
    std::fs::write(pidfile, std::process::id().to_string()).expect("write pid file");
    std::thread::sleep(std::time::Duration::from_secs(300));
}

/// A worker that crashes with an error that mentions a connection.
fn delegation_crash() {
    send(r#"{"type":"result","is_error":true,"result":"Connection reset by peer; the service is unavailable"}"#);
    std::process::exit(3);
}

/// A normal worker with a misbehaving reviewer: `edit` changes a file,
/// `escape` reports a finding outside the project, `hang` never answers.
fn delegation_bad_reviewer(kind: &str, prompt: &str) {
    if !prompt.contains("independent Zest reviewer") {
        delegation(prompt);
        return;
    }
    match kind {
        "edit" => {
            std::fs::write("reviewer.txt", "reviewer edit\n").expect("write reviewer edit");
            send(r#"{"type":"result","response":"{\"decision\":\"accepted\",\"summary\":\"fixed it myself\",\"findings\":[]}"}"#);
        }
        "escape" => send(r#"{"type":"result","response":"{\"decision\":\"changes_requested\",\"summary\":\"see outside\",\"findings\":[{\"severity\":\"blocking\",\"path\":\"../outside.txt\",\"message\":\"look here\"}]}"}"#),
        _ => std::thread::sleep(std::time::Duration::from_secs(300)),
    }
}

/// A worker that edits a file, then goes silent and never finishes.
fn delegation_hang() {
    std::fs::write("partial.txt", "unfinished work
").expect("write partial fixture change");
    std::thread::sleep(std::time::Duration::from_secs(300));
}

fn stream() {
    send(r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hello"}}}"#);
    send(r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","id":"tool-1","name":"Read"}}}"#);
    send(r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-1"}]}}"#);
    send(r#"{"type":"result","response":"hello"}"#);
}

/// A long turn that keeps talking: five deltas 400 ms apart, then the
/// result. Longer than a one-second limit in total, never silent for one.
fn slow_stream() {
    for _ in 0..5 {
        std::thread::sleep(std::time::Duration::from_millis(400));
        send(r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"."}}}"#);
    }
    send(r#"{"type":"result","response":"....."}"#);
}

/// A CLI that starts and then never prints anything.
fn silent() {
    std::thread::sleep(std::time::Duration::from_secs(300));
}

fn fail_stdout() {
    send(r#"{"type":"result","is_error":true,"result":"You've hit your usage limit. Try again later."}"#);
    std::process::exit(1);
}

fn wait_for_eof() {
    send(r#"{"type":"result","response":"finished"}"#);
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();
    let _ = reader.read_line(&mut line);
}

/// Mimic Claude `--input-format stream-json`: emit initialize, then wait for
/// an initialize ack and a JSON user message before producing a result.
fn stream_json_input() {
    send(r#"{"type":"control_request","request_id":"init-1","request":{"subtype":"initialize"}}"#);
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut saw_user = false;
    let mut saw_init_ack = false;
    while !saw_user || !saw_init_ack {
        let line = receive(&mut reader);
        if line.contains("control_response") && line.contains("init-1") {
            saw_init_ack = true;
        }
        if line.contains("\"type\":\"user\"") || line.contains("\"type\": \"user\"") {
            saw_user = true;
        }
    }
    send(r#"{"type":"result","response":"got user"}"#);
}

/// Ask permission, wait for the host reply, then finish. Used to prove that
/// time spent in `respond()` is not counted against `timeout_secs`.
fn ask_then_result() {
    send(r#"{"type":"control_request","request_id":"tool-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo hi"}}}"#);
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let line = receive(&mut reader);
    assert!(
        line.contains("control_response"),
        "expected a permission reply, got {line}"
    );
    send(r#"{"type":"result","response":"ran"}"#);
}

fn acp() {
    let stdin = io::stdin();
    let mut reader = stdin.lock();

    let _ = receive(&mut reader);
    send(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#);

    let _ = receive(&mut reader);
    send(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"smoke-session"}}"#);

    let _ = receive(&mut reader);
    send(r#"{"jsonrpc":"2.0","id":10,"method":"fs/read_text_file","params":{"path":"input.txt"}}"#);
    assert!(receive(&mut reader).contains("source"));

    send(r#"{"jsonrpc":"2.0","id":11,"method":"fs/write_text_file","params":{"path":"output.txt","content":"created"}}"#);
    assert!(receive(&mut reader).contains(r#""id":11"#));

    send(r#"{"jsonrpc":"2.0","id":12,"method":"terminal/create","params":{"command":"rustc","args":["--version"],"cwd":".","outputByteLimit":4096}}"#);
    assert!(receive(&mut reader).contains("terminalId"));

    send(r#"{"jsonrpc":"2.0","id":13,"method":"terminal/wait_for_exit","params":{"terminalId":"zest-terminal-1"}}"#);
    assert!(receive(&mut reader).contains(r#""id":13"#));

    send(r#"{"jsonrpc":"2.0","id":14,"method":"terminal/output","params":{"terminalId":"zest-terminal-1"}}"#);
    assert!(receive(&mut reader).contains("rustc"));

    send(r#"{"jsonrpc":"2.0","id":4,"method":"session/request_permission","params":{"options":[{"optionId":"reject-once","kind":"reject_once"}]}}"#);
    assert!(receive(&mut reader).contains("cancelled"));

    send(r#"{"jsonrpc":"2.0","id":5,"method":"session/request_permission","params":{"options":[{"optionId":"allow-once","kind":"allow_once"}]}}"#);
    assert!(receive(&mut reader).contains("allow-once"));

    send(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"smoke-session","update":{"sessionUpdate":"usage_update","used":22,"size":1000,"cost":{"amount":0.02,"currency":"USD"}}}}"#);
    send(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"smoke-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"acp ok"}}}}"#);
    send(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#);
}

/// Claude Code stopped mid-turn: it waits for the `interrupt` control
/// request, asks one last permission (which must be denied), ends the turn
/// with a `result`, and exits on stdin EOF, leaving `marker` as proof that
/// it was closed rather than killed.
fn claude_interrupt(marker: &str) {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let prompt = receive(&mut reader);
    assert!(prompt.contains("\"type\":\"user\""), "{prompt}");
    send(r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"working"}}}"#);

    let interrupt = receive(&mut reader);
    assert!(
        interrupt.contains("\"control_request\"") && interrupt.contains("\"interrupt\""),
        "{interrupt}"
    );
    send(r#"{"type":"control_request","request_id":"tool-9","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf build"}}}"#);
    let reply = receive(&mut reader);
    assert!(
        reply.contains("\"tool-9\"") && reply.contains("\"deny\""),
        "{reply}"
    );
    send(r#"{"type":"control_response","response":{"subtype":"success","request_id":"zest-interrupt"}}"#);
    send(r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":[]}"#);

    let mut rest = String::new();
    while reader.read_line(&mut rest).unwrap_or(0) > 0 {
        rest.clear();
    }
    std::fs::write(marker, "closed").expect("write marker");
}

/// The number after `"id":` in a JSON-RPC line.
fn request_id(line: &str) -> u64 {
    let start = line.find("\"id\":").expect("request has an id") + 5;
    line[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .expect("numeric id")
}

/// A Codex app-server through one turn that the user stops. Started as
/// `<fixture> app-server`, like the real CLI.
fn codex_app_server() {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let initialize = receive(&mut reader);
    assert!(initialize.contains("\"initialize\""), "{initialize}");
    send(&format!(
        r#"{{"id":{},"result":{{"userAgent":"fixture/0.172.0"}}}}"#,
        request_id(&initialize)
    ));
    assert!(receive(&mut reader).contains("\"initialized\""));
    let account = receive(&mut reader);
    assert!(account.contains("\"account/read\""), "{account}");
    send(&format!(
        r#"{{"id":{},"result":{{"account":{{"type":"apiKey"}},"userId":null,"requiresOpenaiAuth":true}}}}"#,
        request_id(&account)
    ));
    let thread = receive(&mut reader);
    assert!(thread.contains("\"thread/start\""), "{thread}");
    send(&format!(
        r#"{{"id":{},"result":{{"thread":{{"id":"t-main"}}}}}}"#,
        request_id(&thread)
    ));
    let turn = receive(&mut reader);
    assert!(turn.contains("\"turn/start\""), "{turn}");
    send(&format!(
        r#"{{"id":{},"result":{{"turn":{{"id":"turn-1"}}}}}}"#,
        request_id(&turn)
    ));
    send(r#"{"method":"item/agentMessage/delta","params":{"threadId":"t-main","turnId":"turn-1","itemId":"m1","delta":"working"}}"#);

    // The user pressed Stop.
    let interrupt = receive(&mut reader);
    assert!(
        interrupt.contains("\"turn/interrupt\"") && interrupt.contains("\"turnId\":\"turn-1\""),
        "{interrupt}"
    );
    // Another thread ending is not this turn ending.
    send(r#"{"method":"turn/completed","params":{"threadId":"t-other","turn":{"id":"x","status":"completed"}}}"#);
    // An approval mid-stop must be declined, not shown.
    send(r#"{"id":99,"method":"item/commandExecution/requestApproval","params":{"command":"rm -rf build","cwd":"."}}"#);
    let reply = receive(&mut reader);
    assert!(reply.contains("\"id\":99") && reply.contains("decline"), "{reply}");
    send(&format!(r#"{{"id":{},"result":{{}}}}"#, request_id(&interrupt)));
    send(r#"{"method":"turn/completed","params":{"threadId":"t-main","turn":{"id":"turn-1","status":"interrupted"}}}"#);

    // Stay up until Zest lets go, as a kept process does.
    let mut rest = String::new();
    while reader.read_line(&mut rest).unwrap_or(0) > 0 {
        rest.clear();
    }
}

/// A Codex app-server that never answers `turn/interrupt`.
fn codex_ignores_interrupt() {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let interrupt = receive(&mut reader);
    assert!(interrupt.contains("\"turn/interrupt\""), "{interrupt}");
    std::thread::sleep(std::time::Duration::from_secs(300));
}

/// The number after `"id":` in a JSON-RPC line.
fn json_rpc_id(line: &str) -> u64 {
    let start = line.find("\"id\":").expect("message has an id") + 5;
    line[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .expect("numeric id")
}

/// `cursor-agent --model <scenario> acp`: the scenario rides in the model.
fn cursor_by_model(model: &str) {
    match model {
        "cursor-stop" => cursor_stop(),
        "cursor-load" => cursor_load(true),
        "cursor-load-fails" => cursor_load(false),
        other => panic!("unknown cursor fixture scenario: {other}"),
    }
}

/// Cursor through one prompt that the user stops: it waits for
/// `session/cancel`, asks one permission (which must come back `cancelled`),
/// ends the prompt with `stopReason: cancelled`, and stays up.
fn cursor_stop() {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut prompt_id = None;
    loop {
        let line = receive(&mut reader);
        if line.contains("\"initialize\"") {
            send(&format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{{"protocolVersion":1}}}}"#,
                json_rpc_id(&line)
            ));
        } else if line.contains("\"session/new\"") {
            send(&format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{{"sessionId":"s-1","models":{{"currentModelId":"cursor-stop"}}}}}}"#,
                json_rpc_id(&line)
            ));
        } else if line.contains("\"session/set_mode\"") {
            send(&format!(r#"{{"jsonrpc":"2.0","id":{},"result":{{}}}}"#, json_rpc_id(&line)));
        } else if line.contains("\"session/prompt\"") {
            prompt_id = Some(json_rpc_id(&line));
            send(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}}}"#);
        } else if line.contains("\"session/cancel\"") {
            assert!(line.contains("\"sessionId\":\"s-1\""), "{line}");
            let prompt_id = prompt_id.expect("cancel comes after the prompt");
            send(r#"{"jsonrpc":"2.0","id":50,"method":"session/request_permission","params":{"sessionId":"s-1","options":[{"optionId":"allow-once","kind":"allow_once"},{"optionId":"reject-once","kind":"reject_once"}]}}"#);
            let reply = receive(&mut reader);
            assert!(
                reply.contains("\"id\":50") && reply.contains("\"cancelled\""),
                "{reply}"
            );
            send(&format!(
                r#"{{"jsonrpc":"2.0","id":{prompt_id},"result":{{"stopReason":"cancelled"}}}}"#
            ));
            break;
        } else {
            panic!("unexpected message: {line}");
        }
    }
    let mut rest = String::new();
    while reader.read_line(&mut rest).unwrap_or(0) > 0 {
        rest.clear();
    }
}

/// Claude Code (`--print … --input-format stream-json`) on a machine that no
/// longer has the session Zest saved. `--resume <id>` fails the way Claude
/// Code 2.1.302 does; a fresh run must carry the transcript and succeeds.
fn claude_cli(args: &[String]) {
    if let Some(at) = args.iter().position(|arg| arg == "--resume") {
        let id = &args[at + 1];
        send(&format!(
            r#"{{"type":"result","subtype":"error_during_execution","duration_ms":0,"is_error":true,"num_turns":0,"session_id":"{id}","total_cost_usd":0,"errors":["No conversation found with session ID: {id}"]}}"#
        ));
        eprintln!("No conversation found with session ID: {id}");
        std::process::exit(1);
    }
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let prompt = receive(&mut reader);
    assert!(
        prompt.contains("earlier question") && prompt.contains("new question"),
        "a fresh session carries the transcript: {prompt}"
    );
    send(r#"{"type":"system","subtype":"init","session_id":"fresh-1","model":"claude-fixture"}"#);
    send(r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"fresh answer"}}}"#);
    send(r#"{"type":"result","subtype":"success","is_error":false,"result":"fresh answer","session_id":"fresh-1"}"#);
    let mut rest = String::new();
    while reader.read_line(&mut rest).unwrap_or(0) > 0 {
        rest.clear();
    }
}

/// A fresh `cursor-agent` asked to continue session `stored-1`. It advertises
/// `loadSession`, and either loads it (replaying the old answer first, as ACP
/// agents do) or no longer has it.
fn cursor_load(has_session: bool) {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    loop {
        let line = receive(&mut reader);
        let id = json_rpc_id(&line);
        if line.contains("\"initialize\"") {
            send(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true}}}}}}"#
            ));
        } else if line.contains("\"session/load\"") {
            assert!(line.contains("\"sessionId\":\"stored-1\""), "{line}");
            if has_session {
                send(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"stored-1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"earlier question"}}}}"#);
                send(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"stored-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replayed old answer"}}}}"#);
                send(&format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"models":{{"currentModelId":"cursor-load"}}}}}}"#
                ));
            } else {
                send(&format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32603,"message":"Session not found"}}}}"#
                ));
            }
        } else if line.contains("\"session/new\"") {
            assert!(!has_session, "a stored session is loaded, not replaced");
            send(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"sessionId":"s-new","models":{{"currentModelId":"cursor-load-fails"}}}}}}"#
            ));
        } else if line.contains("\"session/set_mode\"") {
            send(&format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#));
        } else if line.contains("\"session/prompt\"") {
            let answer = if has_session {
                assert!(
                    line.contains("new question") && !line.contains("earlier question"),
                    "a loaded session gets only the new message: {line}"
                );
                "loaded answer"
            } else {
                assert!(
                    line.contains("earlier question"),
                    "a fresh session gets the transcript: {line}"
                );
                "fresh answer"
            };
            let session = if has_session { "stored-1" } else { "s-new" };
            send(&format!(
                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"{session}","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{answer}"}}}}}}}}"#
            ));
            send(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"end_turn"}}}}"#
            ));
            break;
        } else {
            panic!("unexpected message: {line}");
        }
    }
    let mut rest = String::new();
    while reader.read_line(&mut rest).unwrap_or(0) > 0 {
        rest.clear();
    }
}

/// The text after `key` in a compact JSON line, up to the closing quote.
fn string_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let start = line.find(key)? + key.len();
    let rest = &line[start..];
    Some(&rest[..rest.find('"')?])
}

/// The number after `key` in a compact JSON line.
fn number_after(line: &str, key: &str) -> Option<u64> {
    let start = line.find(key)? + key.len();
    line[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

/// Replays CLI traffic recorded by `scripts/record-cli-traffic.mjs`.
///
/// Each script line is one step, in the order the recording saw them:
/// - `{"expect":"<method>","id":<n>}`: the next request (or, without
///   `id`, notification) Zest sends must be `<method>`. Recorded request
///   ids are mapped to the ids Zest actually used.
/// - `{"send":<message>}`: what the CLI wrote, sent as-is, except that a
///   response's leading `"id":<n>` is mapped to Zest's id.
///
/// A request that is not the one expected is answered "method not found",
/// as a CLI that lacks it would, and the step keeps waiting. A request the
/// recording needs and never gets fails the test by never being answered.
fn replay(script: &str) {
    let script = std::fs::read_to_string(script).expect("read the replay script");
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut ids = std::collections::HashMap::<u64, u64>::new();
    for step in script.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(method) = string_after(step, r#"{"expect":""#) {
            loop {
                let line = receive(&mut reader);
                let got = string_after(&line, r#""method":""#);
                let id = number_after(&line, r#""id":"#);
                if got == Some(method) {
                    if let (Some(recorded), Some(id)) = (number_after(step, r#""id":"#), id) {
                        ids.insert(recorded, id);
                    }
                    break;
                }
                if let (Some(other), Some(id)) = (got, id) {
                    eprintln!("replay: answered {other} as unknown while waiting for {method}");
                    send(&format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"not in the recording"}}}}"#
                    ));
                }
            }
        } else if let Some(message) = step
            .strip_prefix(r#"{"send":"#)
            .and_then(|rest| rest.strip_suffix('}'))
        {
            let mapped = number_after(message, r#"{"id":"#)
                .filter(|_| message.contains(r#""result":"#) || message.contains(r#""error":"#))
                .filter(|_| !message.contains(r#""method":"#))
                .and_then(|recorded| ids.get(&recorded).map(|id| (recorded, *id)));
            match mapped {
                Some((recorded, id)) => send(&message.replacen(
                    &format!(r#"{{"id":{recorded},"#),
                    &format!(r#"{{"id":{id},"#),
                    1,
                )),
                None => send(message),
            }
        } else {
            panic!("unknown replay step: {step}");
        }
    }
    let mut rest = String::new();
    while reader.read_line(&mut rest).unwrap_or(0) > 0 {
        rest.clear();
    }
}

fn main() {
    // A recorded CLI conversation in the working directory takes precedence:
    // providers start their CLI in the project root, whatever its arguments.
    if std::path::Path::new("zest-replay.jsonl").is_file() {
        replay("zest-replay.jsonl");
        return;
    }
    let mut args = env::args();
    match args.nth(1).as_deref() {
        Some("headless") => headless(),
        Some("stream") => stream(),
        Some("slow_stream") => slow_stream(),
        Some("silent") => silent(),
        Some("fail_stdout") => fail_stdout(),
        Some("wait_for_eof") => wait_for_eof(),
        Some("stream_json_input") => stream_json_input(),
        Some("ask_then_result") => ask_then_result(),
        Some("acp") => acp(),
        Some("--print") => claude_cli(&args.collect::<Vec<_>>()),
        Some("--model") => cursor_by_model(&args.next().unwrap_or_default()),
        Some("app-server") => codex_app_server(),
        Some("codex_ignores_interrupt") => codex_ignores_interrupt(),
        Some("claude_interrupt") => claude_interrupt(&args.next().expect("marker file")),
        Some("delegation") => delegation(&args.next().unwrap_or_default()),
        Some("delegation_hang") => delegation_hang(),
        Some("delegation_bad_reviewer") => {
            let kind = args.next().expect("reviewer kind");
            delegation_bad_reviewer(&kind, &args.next().unwrap_or_default())
        }
        Some("delegation_crash") => delegation_crash(),
        Some("spawn_grandchild") => spawn_grandchild(&args.next().expect("pid file")),
        Some("sleeper") => sleeper(&args.next().expect("pid file")),
        Some("delegation_line7") => delegation_line7(&args.next().unwrap_or_default()),
        Some("delegation_file") => {
            let kind = args.next().expect("file kind");
            delegation_file(&kind, &args.next().unwrap_or_default())
        }
        Some("delegation_flaky_reviewer") => {
            let counter = args.next().expect("counter file");
            let failures = args.next().expect("failure count");
            delegation_flaky_reviewer(&counter, &failures, &args.next().unwrap_or_default())
        }
        other => panic!("unknown external-agent fixture mode: {other:?}"),
    }
}
