//! What the user typed into the input box: plain text or a /command.

use crate::event::{CertAction, Command};

/// irssi-style window commands; numbers are 1-based, as typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    Goto(usize),
    Move(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Send(Command),
    /// /query: open (or switch to) a DM buffer, maybe sending a first line.
    OpenQuery {
        nick: String,
        text: Option<String>,
    },
    Window(WindowAction),
    /// /react: react to the marked line, else the last one someone else
    /// said, with this emoji (the app knows which line).
    React(String),
    /// /reply: reply to that line with this text.
    Reply(String),
    /// /version: which hirc this is (the app knows its version).
    Version,
}

/// Every command `parse` knows (case-insensitive), for the input line to
/// show a recognised command as one.
pub const COMMANDS: &[&str] = &[
    "window",
    "win",
    "me",
    "join",
    "j",
    "part",
    "leave",
    "msg",
    "privmsg",
    "query",
    "q",
    "nick",
    "raw",
    "quote",
    "topic",
    "oper",
    "cert",
    "whois",
    "wi",
    "react",
    "reply",
    "quit",
    "disconnect",
    "reconnect",
    "version",
];

/// The command a line starts with (`/me waves` is `me`), if it is one.
pub fn leading(input: &str) -> Option<&str> {
    verb(input).and_then(|(cmd, verb)| (verb == Verb::Known).then_some(cmd))
}

/// What a line's `/verb` is, as far as can be told while it is typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    /// A command hirc knows, and not the start of a longer one still
    /// being typed (`/me`, or `/j ` once a space ends it).
    Known,
    /// Not a command (`/jion `), or the start of none (`/xq`).
    Unknown,
    /// Still being typed, and the start of a command (`/jo`, or `/j`,
    /// which `/join` begins): nothing to say yet.
    Typing,
}

/// The `/verb` a line starts with, and what it is (`Verb`). `None` for
/// chat, `//` (a literal slash) included.
pub fn verb(input: &str) -> Option<(&str, Verb)> {
    let rest = after_slash(input)?;
    let (cmd, ended) = rest.split_once(' ').map_or((rest, false), |(c, _)| (c, true));
    if cmd.is_empty() {
        return None;
    }
    let lower = cmd.to_ascii_lowercase();
    let known = COMMANDS.contains(&lower.as_str());
    let longer = COMMANDS.iter().any(|c| c.len() > lower.len() && c.starts_with(&lower));
    let verb = match (ended || !longer, known) {
        (false, _) => Verb::Typing,
        (true, true) => Verb::Known,
        (true, false) => Verb::Unknown,
    };
    Some((cmd, verb))
}

fn is_channel(s: &str) -> bool {
    s.starts_with(['#', '&'])
}

/// What follows the slash of a command line: `None` for chat, `//` (a
/// literal slash) included. The line is not trimmed at the front, so
/// ` /raw` is chat, as `parse` reads it.
pub fn after_slash(input: &str) -> Option<&str> {
    input.strip_prefix('/').filter(|r| !r.starts_with('/'))
}

/// `target` is the current buffer's channel or nick (`None` in the server
/// buffer). Errors are short sentences to show the user.
pub fn parse(input: &str, network: &str, target: Option<&str>) -> Result<Input, String> {
    let net = network.to_owned();
    let here = || target.map(str::to_owned).ok_or_else(|| "This buffer has no channel or nick. Use /msg or /join.".to_owned());
    let input = input.trim_end();
    let Some(rest) = after_slash(input) else {
        let text = input.strip_prefix('/').unwrap_or(input).to_owned();
        return Ok(Input::Send(Command::Say { network: net, target: here()?, text }));
    };
    let (cmd, args) = rest.split_once(' ').unwrap_or((rest, ""));
    let args = args.trim();
    let (first, tail) = args.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((args, ""));
    let opt = |s: &str| (!s.is_empty()).then(|| s.to_owned());
    if matches!(cmd.to_ascii_lowercase().as_str(), "window" | "win") {
        let number = |s: &str| s.parse::<usize>().ok().filter(|&n| n >= 1);
        let action = match (first.to_ascii_lowercase().as_str(), tail) {
            ("move", n) => number(n).map(WindowAction::Move),
            ("goto", n) => number(n).map(WindowAction::Goto),
            (n, "") => number(n).map(WindowAction::Goto),
            _ => None,
        };
        return action.map(Input::Window).ok_or_else(|| "Usage: /window <number> | /window move <number>".to_owned());
    }
    match cmd.to_ascii_lowercase().as_str() {
        "react" if !first.is_empty() => return Ok(Input::React(first.to_owned())),
        "reply" if !args.is_empty() => return Ok(Input::Reply(args.to_owned())),
        "react" => return Err("Usage: /react <emoji>".into()),
        "version" => return Ok(Input::Version),
        "reply" => return Err("Usage: /reply <text>".into()),
        _ => {}
    }
    let cmd = match cmd.to_ascii_lowercase().as_str() {
        "me" if args.is_empty() => return Err("Usage: /me <text>".into()),
        "me" => Command::Action { network: net, target: here()?, text: args.to_owned() },
        "join" | "j" if !first.is_empty() => Command::Join { network: net, channel: first.to_owned(), key: opt(tail) },
        // Bare, in a channel's window: back into that channel, as a bare
        // /part leaves it (irssi).
        "join" | "j" if target.is_some_and(is_channel) => Command::Join { network: net, channel: here()?, key: None },
        "part" | "leave" if is_channel(first) => Command::Part { network: net, channel: first.to_owned(), reason: opt(tail) },
        "part" | "leave" => Command::Part { network: net, channel: here()?, reason: opt(args) },
        "msg" | "privmsg" if !first.is_empty() && !tail.is_empty() => Command::Say { network: net, target: first.to_owned(), text: tail.to_owned() },
        "query" | "q" if !first.is_empty() => return Ok(Input::OpenQuery { nick: first.to_owned(), text: opt(tail) }),
        "nick" if !first.is_empty() => Command::Nick { network: net, nick: first.to_owned() },
        "raw" | "quote" if !args.is_empty() => Command::Raw { network: net, line: args.to_owned() },
        "topic" => {
            let chan = here()?;
            let line = if args.is_empty() { format!("TOPIC {chan}") } else { format!("TOPIC {chan} :{args}") };
            Command::Raw { network: net, line }
        }
        // The password is the last parameter, whole: a space or a leading
        // colon would otherwise cut or eat it. None is sent bare, for an
        // oper the server knows by client certificate (Ergo's certfp).
        "oper" if !first.is_empty() && tail.is_empty() => Command::Raw { network: net, line: format!("OPER {first}") },
        "oper" if !first.is_empty() => {
            let colon = if tail.contains(' ') || tail.starts_with(':') { ":" } else { "" };
            Command::Raw { network: net, line: format!("OPER {first} {colon}{tail}") }
        }
        "oper" => return Err("Usage: /oper <name> [password]".into()),
        "cert" => {
            let action = match args.to_ascii_lowercase().as_str() {
                "" => CertAction::Show,
                "new" => CertAction::New,
                "new confirm" => CertAction::NewConfirmed,
                _ => return Err("Usage: /cert [new [confirm]]".into()),
            };
            Command::Cert { network: net, window: target.map(str::to_owned), action }
        }
        // Bare, in a private chat: the person on the other end.
        "whois" | "wi" => {
            let nick = match first {
                "" => target.filter(|t| !is_channel(t)).ok_or("Usage: /whois <nick>")?,
                n => n,
            };
            Command::Whois { network: net, nick: nick.to_owned(), window: target.map(str::to_owned) }
        }
        "quit" | "disconnect" => Command::Disconnect { network: net, reason: opt(args) },
        "reconnect" => Command::Reconnect { network: net },
        "join" | "j" | "msg" | "privmsg" | "query" | "q" | "nick" | "raw" | "quote" => return Err(format!("/{cmd} needs more arguments")),
        _ => return Err(format!("Unknown command /{cmd}")),
    };
    Ok(Input::Send(cmd))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Input, String> {
        parse(s, "net", Some("#chan"))
    }

    #[test]
    fn cert_shows_makes_or_replaces() {
        let cert = |action, window: Option<&str>| Ok(Input::Send(Command::Cert { network: "net".into(), window: window.map(str::to_owned), action }));
        assert_eq!(p("/cert"), cert(CertAction::Show, Some("#chan")));
        assert_eq!(parse("/cert", "net", None), cert(CertAction::Show, None));
        assert_eq!(p("/cert new"), cert(CertAction::New, Some("#chan")));
        assert_eq!(p("/CERT NEW CONFIRM"), cert(CertAction::NewConfirmed, Some("#chan")));
        assert_eq!(p("/cert old"), Err("Usage: /cert [new [confirm]]".into()));
    }

    #[test]
    fn oper_sends_name_and_password() {
        let raw = |line: &str| Ok(Input::Send(Command::Raw { network: "net".into(), line: line.into() }));
        assert_eq!(p("/oper alice s3cret"), raw("OPER alice s3cret"));
        assert_eq!(p("/OPER alice s3cret"), raw("OPER alice s3cret"));
        // Works from the server buffer, where there is no target.
        assert_eq!(parse("/oper alice s3cret", "net", None), raw("OPER alice s3cret"));
        // A password with spaces is not cut. None is sent bare, for an oper
        // known by client certificate; no name is a usage error.
        assert_eq!(p("/oper alice two words"), raw("OPER alice :two words"));
        assert_eq!(p("/oper alice :colon"), raw("OPER alice ::colon"));
        assert_eq!(p("/oper alice"), raw("OPER alice"));
        assert_eq!(p("/oper"), Err("Usage: /oper <name> [password]".into()));
    }

    #[test]
    fn whois_asks_about_a_nick_from_this_window() {
        let whois =
            |nick: &str, window: Option<&str>| Ok(Input::Send(Command::Whois { network: "net".into(), nick: nick.into(), window: window.map(str::to_owned) }));
        assert_eq!(p("/whois bob"), whois("bob", Some("#chan")));
        assert_eq!(p("/WI bob"), whois("bob", Some("#chan")));
        assert_eq!(parse("/whois bob", "net", None), whois("bob", None));
        // Bare, in a private chat: the person on the other end.
        assert_eq!(parse("/whois", "net", Some("bob")), whois("bob", Some("bob")));
        assert_eq!(p("/whois"), Err("Usage: /whois <nick>".into()));
        assert_eq!(parse("/whois", "net", None), Err("Usage: /whois <nick>".into()));
    }

    #[test]
    fn react_and_reply_take_what_follows() {
        assert_eq!(p("/react 🎉"), Ok(Input::React("🎉".into())));
        assert_eq!(p("/reply the usual"), Ok(Input::Reply("the usual".into())));
        assert!(p("/react").is_err());
        assert!(p("/reply").is_err());
    }

    #[test]
    fn version_needs_no_network_or_window() {
        assert_eq!(p("/version"), Ok(Input::Version));
        assert_eq!(p("/VERSION"), Ok(Input::Version));
        assert_eq!(parse("/version", "net", None), Ok(Input::Version), "in the server buffer too");
    }

    #[test]
    fn every_listed_command_is_parsed() {
        for c in COMMANDS {
            assert!(!matches!(p(&format!("/{c} x y")), Err(e) if e.starts_with("Unknown")), "{c}");
        }
        assert_eq!(leading("/me waves"), Some("me"));
        assert_eq!(leading("/JOIN"), Some("JOIN"));
        assert_eq!(leading("/mw waves"), None);
        assert_eq!(leading("//me"), None);
        assert_eq!(leading("me"), None);
        assert_eq!(verb("/jion #a"), Some(("jion", Verb::Unknown)));
        assert_eq!(verb("/join #a"), Some(("join", Verb::Known)));
        assert_eq!(verb("/JOIN"), Some(("JOIN", Verb::Known)));
        // While a verb is typed, the start of a command is not yet wrong.
        assert_eq!(verb("/jo"), Some(("jo", Verb::Typing)));
        assert_eq!(verb("/j"), Some(("j", Verb::Typing)));
        assert_eq!(verb("/j #a"), Some(("j", Verb::Known)));
        assert_eq!(verb("/jo #a"), Some(("jo", Verb::Unknown)));
        // The start of nothing hirc knows is wrong at once; a whole
        // command that begins no other is right at once.
        assert_eq!(verb("/xq"), Some(("xq", Verb::Unknown)));
        assert_eq!(verb("/me"), Some(("me", Verb::Known)));
        assert_eq!(verb("/"), None);
        assert_eq!(verb("//me"), None);
    }

    #[test]
    fn bare_me_is_a_usage_error() {
        for s in ["/me", "/ME", "/me   "] {
            assert_eq!(p(s), Err("Usage: /me <text>".to_owned()), "{s}");
        }
    }

    fn send(s: &str) -> Command {
        match p(s) {
            Ok(Input::Send(c)) => c,
            other => panic!("{s}: {other:?}"),
        }
    }

    #[test]
    fn plain_text_says_to_current_target() {
        assert_eq!(send("hello"), Command::Say { network: "net".into(), target: "#chan".into(), text: "hello".into() });
        assert_eq!(send("//not a command"), Command::Say { network: "net".into(), target: "#chan".into(), text: "/not a command".into() });
    }

    #[test]
    fn server_buffer_rejects_plain_text() {
        assert!(parse("hello", "net", None).is_err());
        assert!(matches!(parse("/join #x", "net", None), Ok(Input::Send(Command::Join { .. }))));
    }

    #[test]
    fn commands() {
        assert_eq!(send("/me waves"), Command::Action { network: "net".into(), target: "#chan".into(), text: "waves".into() });
        assert_eq!(send("/join #x key"), Command::Join { network: "net".into(), channel: "#x".into(), key: Some("key".into()) });
        assert_eq!(send("/J #x"), Command::Join { network: "net".into(), channel: "#x".into(), key: None });
        assert_eq!(send("/part"), Command::Part { network: "net".into(), channel: "#chan".into(), reason: None });
        assert_eq!(send("/part bye all"), Command::Part { network: "net".into(), channel: "#chan".into(), reason: Some("bye all".into()) });
        assert_eq!(send("/part #other bye"), Command::Part { network: "net".into(), channel: "#other".into(), reason: Some("bye".into()) });
        assert_eq!(send("/msg bob hi there"), Command::Say { network: "net".into(), target: "bob".into(), text: "hi there".into() });
        assert_eq!(send("/nick newme"), Command::Nick { network: "net".into(), nick: "newme".into() });
        assert_eq!(send("/raw PRIVMSG x :y"), Command::Raw { network: "net".into(), line: "PRIVMSG x :y".into() });
        assert_eq!(send("/quote WHO #x"), Command::Raw { network: "net".into(), line: "WHO #x".into() });
        assert_eq!(send("/topic new topic"), Command::Raw { network: "net".into(), line: "TOPIC #chan :new topic".into() });
        assert_eq!(send("/quit later"), Command::Disconnect { network: "net".into(), reason: Some("later".into()) });
        assert_eq!(send("/reconnect"), Command::Reconnect { network: "net".into() });
    }

    #[test]
    fn query_opens_a_buffer() {
        assert_eq!(p("/query bob"), Ok(Input::OpenQuery { nick: "bob".into(), text: None }));
        assert_eq!(p("/query bob hey"), Ok(Input::OpenQuery { nick: "bob".into(), text: Some("hey".into()) }));
    }

    #[test]
    fn window_commands() {
        let w = |s: &str| parse(s, "net", None);
        assert_eq!(w("/window 3"), Ok(Input::Window(WindowAction::Goto(3))));
        assert_eq!(w("/WIN goto 2"), Ok(Input::Window(WindowAction::Goto(2))));
        assert_eq!(w("/window move 1"), Ok(Input::Window(WindowAction::Move(1))));
        let usage = Err("Usage: /window <number> | /window move <number>".to_owned());
        for s in ["/window", "/window 0", "/window move x", "/window move", "/window 1 2"] {
            assert_eq!(w(s), usage, "{s}");
        }
    }

    #[test]
    fn bare_join_rejoins_the_channel_window() {
        assert_eq!(send("/join"), Command::Join { network: "net".into(), channel: "#chan".into(), key: None });
        assert_eq!(send("/J "), Command::Join { network: "net".into(), channel: "#chan".into(), key: None });
        // Nowhere to rejoin: a query or the server window.
        assert_eq!(parse("/join", "net", Some("bob")), Err("/join needs more arguments".to_owned()));
        assert_eq!(parse("/j", "net", None), Err("/j needs more arguments".to_owned()));
    }

    #[test]
    fn errors() {
        assert!(parse("/join", "net", Some("bob")).is_err());
        assert!(p("/msg bob").is_err());
        assert!(p("/frobnicate").unwrap_err().contains("/frobnicate"));
        assert!(parse("/part", "net", None).is_err());
    }
}
