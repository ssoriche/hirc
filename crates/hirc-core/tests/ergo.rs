//! hirc-core against a real Ergo. Run with:
//!   scripts/ergo-test.sh setup
//!   cargo test -p hirc-core --features ergo-tests --test ergo

#![cfg(feature = "ergo-tests")]

mod common;

use common::events::{applied_until, line_in, net, next_matching, page, said};
use common::{Ergo, Raw, register_account, register_always_on};
use hirc_core::config::{Config, Sasl, Server};
use hirc_core::event::{CertAction, Command, ConnStatus, Event, Target};
use hirc_core::store::{Delivery, Line, LineKind};
use std::time::Duration;

fn alice(ergo: &Ergo, password_command: &str) -> Config {
    let mut config = Config::default();
    config.servers.insert(
        "test".into(),
        Server {
            nickname: "alice".into(),
            server: "localhost".into(),
            port: Some(ergo.tls_port),
            root_cert_path: Some(ergo.ca.clone()),
            channels: vec!["#test".into()],
            sasl: Some(Sasl::Plain { username: "alice".into(), password: None, password_file: None, password_command: Some(password_command.into()) }),
            ..Server::default()
        },
    );
    config
}

#[tokio::test(flavor = "multi_thread")]
async fn sasl_join_send_and_receive() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let mut bob = Raw::connect(ergo.plain_port, "bob").await;
    bob.send("JOIN #test").await;
    bob.expect("JOIN").await;

    let (tx, mut rx) = net(alice(&ergo, "printf hunter22"));
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;

    tx.send(Command::Say { network: "test".into(), target: "#test".into(), text: "hello from hirc".into() }).unwrap();
    bob.expect("PRIVMSG #test :hello from hirc").await;
    // echo-message: our line shows at once as pending, then the server's
    // echo, with a msgid, is the one copy that stays.
    let pending = next_matching(&mut rx, |e| line_in(e, "#test").filter(|l| l.own && l.text == "hello from hirc")).await;
    assert_eq!((pending.delivery, pending.msgid.as_deref()), (Delivery::Pending, None));
    let own = next_matching(&mut rx, |e| line_in(e, "#test").filter(|l| l.own && l.text == "hello from hirc")).await;
    assert_eq!(own.delivery, Delivery::Sent);
    assert!(own.msgid.is_some());

    bob.send("PRIVMSG #test :hi alice").await;
    // Everything up to bob's line must not contain a second copy of ours.
    let mut seen = Vec::new();
    let got = next_matching(&mut rx, |e| {
        seen.push(e.clone());
        line_in(e, "#test").filter(|l| l.text == "hi alice")
    })
    .await;
    assert_eq!(got.nick.as_deref(), Some("bob"));
    assert!(got.msgid.is_some());
    assert!(!got.own);
    assert!(seen.iter().all(|ev| line_in(ev, "#test").is_none_or(|l| l.text != "hello from hirc")), "duplicate own line");

    // No second echo of our own message showed up in the meantime.
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(ev) = rx.try_recv() {
        assert!(line_in(&ev, "#test").is_none_or(|l| l.text != "hello from hirc"), "duplicate own line");
    }
}

/// A second hirc, without SASL, on the plaintext port.
fn carol(ergo: &Ergo) -> Config {
    let mut config = Config::default();
    config.servers.insert(
        "test".into(),
        Server {
            nickname: "carol".into(),
            server: "localhost".into(),
            port: Some(ergo.plain_port),
            use_tls: false,
            channels: vec!["#test".into()],
            ..Server::default()
        },
    );
    config
}

/// The member list the UI is told follows NAMES, joins, nick changes and parts.
#[tokio::test(flavor = "multi_thread")]
async fn members_follow_names_join_nick_and_part() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let mut bob = Raw::connect(ergo.plain_port, "bob").await;
    bob.send("JOIN #test").await;
    bob.expect("JOIN").await;
    let (_tx, mut rx) = net(alice(&ergo, "printf hunter22"));
    let members = |want: &'static [&'static str]| {
        move |e: &Event| match e {
            Event::Members { channel, nicks, .. } if channel.eq_ignore_ascii_case("#test") && nicks.iter().map(String::as_str).eq(want.iter().copied()) => {
                Some(())
            }
            _ => None,
        }
    };
    next_matching(&mut rx, members(&["alice", "bob"])).await;
    let mut carol = Raw::connect(ergo.plain_port, "carol").await;
    carol.send("JOIN #test").await;
    next_matching(&mut rx, members(&["alice", "bob", "carol"])).await;
    bob.send("NICK robert").await;
    next_matching(&mut rx, members(&["alice", "carol", "robert"])).await;
    carol.send("PART #test").await;
    next_matching(&mut rx, members(&["alice", "robert"])).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn multiline_round_trip() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let (tx, mut rx) = net(alice(&ergo, "printf hunter22"));
    let limits = next_matching(&mut rx, |e| match e {
        Event::Multiline { limits, .. } => Some(*limits),
        _ => None,
    })
    .await;
    // The harness's own limits, read from its CAP LS.
    assert_eq!(limits, Some(hirc_core::multiline::Limits { max_bytes: 4096, max_lines: Some(100) }));
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    let (_ctx, mut crx) = net(carol(&ergo));
    next_matching(&mut crx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;

    tx.send(Command::Say { network: "test".into(), target: "#test".into(), text: "one\ntwo\nthree".into() }).unwrap();
    // Carol gets it as one message of three lines.
    let got = next_matching(&mut crx, |e| line_in(e, "#test").filter(|l| l.nick.as_deref() == Some("alice") && l.kind == LineKind::Privmsg)).await;
    assert_eq!(got.text, "one\ntwo\nthree");
    assert!(got.msgid.is_some());
    // Alice's echo comes back as one message too, with the server's msgid.
    let own = next_matching(&mut rx, |e| line_in(e, "#test").filter(|l| l.own && l.kind == LineKind::Privmsg && l.msgid.is_some())).await;
    assert_eq!(own.text, "one\ntwo\nthree");
    assert_eq!(own.msgid, got.msgid);
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_sasl_password_stops_without_retrying() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let (_tx, mut rx) = net(alice(&ergo, "printf wrong"));
    let reason = next_matching(&mut rx, |e| match e {
        Event::Status { status: ConnStatus::Failed { reason }, .. } => Some(reason.clone()),
        _ => None,
    })
    .await;
    assert!(reason.contains("SASL"), "{reason}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    while let Ok(ev) = rx.try_recv() {
        assert!(!matches!(ev, Event::Status { status: ConnStatus::Connecting, .. }), "retried after a SASL failure");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failing_password_command_stops() {
    let ergo = Ergo::start();
    let (_tx, mut rx) = net(alice(&ergo, "exit 1"));
    next_matching(&mut rx, |e| matches!(e, Event::Status { status: ConnStatus::Failed { .. }, .. }).then_some(())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_fills_the_gap_without_duplicates_or_news() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let mut bob = Raw::connect(ergo.plain_port, "bob").await;
    bob.send("JOIN #test").await;
    bob.expect("JOIN").await;
    let (tx, mut rx) = net(alice(&ergo, "printf hunter22"));
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    // Take the join's own LATEST page first, so it can't be counted as gap fill.
    page(&mut rx, "#test").await;
    bob.send("PRIVMSG #test :before the drop").await;
    next_matching(&mut rx, |e| line_in(e, "#test").filter(|l| l.text == "before the drop")).await;

    tx.send(Command::Disconnect { network: "test".into(), reason: Some("brb".into()) }).unwrap();
    bob.expect("QUIT").await;
    for i in 1..=3 {
        bob.send(&format!("PRIVMSG #test :gap {i}")).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    tx.send(Command::Reconnect { network: "test".into() }).unwrap();

    // Everything until the gap is in: no gap line comes live, and the
    // line we had is never asked for again.
    let mut got = Vec::new();
    let mut live = Vec::new();
    while got.len() < 3 {
        let ev = next_matching(&mut rx, |e| Some(e.clone())).await;
        match ev {
            Event::History { lines, .. } => {
                assert!(lines.iter().all(|l| l.replayed));
                got.extend(said(&lines));
            }
            Event::Line { line, .. } if line.text.starts_with("gap") || line.text == "before the drop" => live.push(line.text),
            _ => {}
        }
    }
    assert_eq!(got, ["gap 1", "gap 2", "gap 3"]);
    assert!(live.is_empty(), "came live: {live:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn history_pages_both_ways_at_the_servers_limit() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let mut bob = Raw::connect(ergo.plain_port, "bob").await;
    let limit: usize = bob.isupport_value("CHATHISTORY").await.parse().unwrap();
    bob.send("JOIN #test").await;
    bob.expect("JOIN").await;
    let total = 2 * limit + 5;
    for i in 0..total {
        bob.send(&format!("PRIVMSG #test :n{i}")).await;
    }
    bob.send("PING :sent").await;
    bob.expect("PONG").await;

    // A page bigger than the server's limit is asked for as the limit.
    let mut config = alice(&ergo, "printf hunter22");
    config.servers.get_mut("test").unwrap().history_page_size = Some(10_000);
    let (tx, mut rx) = net(config);
    let mut seen: Vec<String> = Vec::new();
    let mut ids = std::collections::HashSet::new();
    let mut take = |lines: &[Line], seen: &mut Vec<String>| {
        for l in lines {
            assert!(ids.insert(l.msgid.clone().unwrap()), "duplicate {l:?}");
        }
        seen.extend(said(lines));
    };
    let (lines, start) = page(&mut rx, "#test").await;
    assert!(!start && lines.len() <= limit);
    take(&lines, &mut seen);
    // Scroll to the top until the server has nothing older.
    loop {
        tx.send(Command::Older { network: "test".into(), target: "#test".into() }).unwrap();
        let (lines, start) = page(&mut rx, "#test").await;
        assert!(lines.len() <= limit);
        take(&lines, &mut seen);
        if start {
            assert!(lines.is_empty());
            break;
        }
    }
    let mut want: Vec<String> = (0..total).map(|i| format!("n{i}")).collect();
    seen.sort();
    want.sort();
    assert_eq!(seen, want);

    // And forward: more than a page while away comes in pages, each line once.
    tx.send(Command::Disconnect { network: "test".into(), reason: None }).unwrap();
    bob.expect("QUIT").await;
    let away = limit + 3;
    for i in 0..away {
        bob.send(&format!("PRIVMSG #test :a{i}")).await;
    }
    bob.send("PING :sent").await;
    bob.expect("PONG").await;
    tx.send(Command::Reconnect { network: "test".into() }).unwrap();
    let mut gap = Vec::new();
    let mut pages = 0;
    while gap.len() < away {
        let (lines, _) = page(&mut rx, "#test").await;
        pages += 1;
        take(&lines, &mut gap);
    }
    assert!(pages >= 2, "{away} lines past a limit of {limit} take two pages");
    let mut want: Vec<String> = (0..away).map(|i| format!("a{i}")).collect();
    gap.sort();
    want.sort();
    assert_eq!(gap, want);
}

#[tokio::test(flavor = "multi_thread")]
async fn replayed_joins_parts_and_nicks_are_event_lines() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let mut bob = Raw::connect(ergo.plain_port, "bob").await;
    bob.send("JOIN #test").await;
    bob.expect("JOIN").await;
    let mut erin = Raw::connect(ergo.plain_port, "erin").await;
    erin.send("JOIN #test").await;
    erin.expect("JOIN").await;
    erin.send("NICK erin_").await;
    erin.expect("NICK").await;
    erin.send("PART #test :bye").await;
    erin.expect("PART").await;
    // carol's multiline message, from history, is one line.
    let (ctx, mut crx) = net(carol(&ergo));
    next_matching(&mut crx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    ctx.send(Command::Say { network: "test".into(), target: "#test".into(), text: "one\ntwo".into() }).unwrap();
    bob.expect("PRIVMSG #test").await;

    // The latest page leaves joins and parts out unless asked for them.
    let mut config = alice(&ergo, "printf hunter22");
    config.servers.values_mut().for_each(|s| s.reconnect_joins = true);
    let (_tx, mut rx) = net(config);
    let mut before = Vec::new();
    let (lines, _) = next_matching(&mut rx, |e| {
        before.push(e.clone());
        match e {
            Event::History { target: Target::Channel(c), lines, start, .. } if c == "#test" => Some((lines.clone(), *start)),
            _ => None,
        }
    })
    .await;
    assert!(lines.iter().all(|l| l.replayed));
    let shown: Vec<(LineKind, &str)> = lines.iter().map(|l| (l.kind, l.text.as_str())).collect();
    for want in
        [(LineKind::Join, "erin joined"), (LineKind::Nick, "erin is now known as erin_"), (LineKind::Part, "erin_ left (bye)"), (LineKind::Privmsg, "one\ntwo")]
    {
        assert!(shown.contains(&want), "{want:?} not in {shown:?}");
    }
    // History told us nothing about erin as she is now.
    assert!(!before.iter().any(|e| matches!(e, Event::Peer { nick, .. } if nick.starts_with("erin"))), "{before:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn targets_open_a_query_from_while_we_were_away() {
    let ergo = Ergo::start();
    register_always_on(ergo.plain_port, "alice", "hunter22").await;
    let (tx, mut rx) = net(alice(&ergo, "printf hunter22"));
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    // Something to anchor the next TARGETS on.
    let mut bob = Raw::connect(ergo.plain_port, "bob").await;
    bob.send("JOIN #test").await;
    bob.send("PRIVMSG #test :hi all").await;
    next_matching(&mut rx, |e| line_in(e, "#test").filter(|l| l.text == "hi all")).await;

    tx.send(Command::Disconnect { network: "test".into(), reason: None }).unwrap();
    next_matching(&mut rx, |e| matches!(e, Event::Status { status: ConnStatus::Offline, .. }).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    bob.send("PRIVMSG alice :are you there?").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    tx.send(Command::Reconnect { network: "test".into() }).unwrap();

    let (lines, _) = page(&mut rx, "bob").await;
    assert_eq!(said(&lines), ["are you there?"]);
    assert!(lines.iter().all(|l| l.replayed));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_read_marker_survives_a_restart() {
    let ergo = Ergo::start();
    register_always_on(ergo.plain_port, "alice", "hunter22").await;
    let (tx, mut rx) = net(alice(&ergo, "printf hunter22"));
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    let mut bob = Raw::connect(ergo.plain_port, "bob").await;
    bob.send("JOIN #test").await;
    // Timestamps have millisecond resolution, so each line is sent once the
    // last has arrived, 5 ms apart: a marker must fall between two of them.
    let mut got = Vec::new();
    for t in ["first", "second", "third"] {
        bob.send(&format!("PRIVMSG #test :{t}")).await;
        got.push(next_matching(&mut rx, |e| line_in(e, "#test").filter(|l| l.text == t)).await);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let second = &got[1];
    assert!(got[0].time < second.time && second.time < got[2].time, "{:?}", got.iter().map(|l| l.time).collect::<Vec<_>>());
    tx.send(Command::MarkRead { network: "test".into(), target: "#test".into(), time: second.time }).unwrap();
    // Ergo answers a MARKREAD to the session that sent it with the stored
    // marker: that is the signal the server has it, so wait for it (no sleep).
    next_matching(&mut rx, |e| match e {
        Event::ReadMarker { target: Target::Channel(c), time: Some(t), .. } if c == "#test" && *t == second.time => Some(()),
        _ => None,
    })
    .await;
    tx.send(Command::Disconnect { network: "test".into(), reason: None }).unwrap();
    next_matching(&mut rx, |e| matches!(e, Event::Status { status: ConnStatus::Offline, .. }).then_some(())).await;

    // A fresh hirc: its store learns the marker and the history, in either order.
    let (_tx2, mut rx2) = net(alice(&ergo, "printf hunter22"));
    let mut store = hirc_core::store::Store::new(["test".to_string()]);
    let (mut marker, mut third) = (false, false);
    while !(marker && third) {
        let ev = next_matching(&mut rx2, |e| Some(e.clone())).await;
        marker |= matches!(&ev, Event::ReadMarker { target: Target::Channel(c), time: Some(_), .. } if c == "#test");
        third |= matches!(&ev, Event::History { lines, .. } if lines.iter().any(|l| l.text == "third"));
        store.apply(ev);
    }
    let b = store.buffer_ix(0, &Target::Channel("#test".into()));
    let buf = &store.networks[0].buffers[b];
    let ix = buf.first_unread().expect("something unread");
    assert_eq!(buf.lines[ix].text, "third");
    assert_eq!(buf.unread, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_shows_the_cache_first_and_fetches_only_the_gap() {
    let ergo = Ergo::start();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.db");
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let mut bob = Raw::connect(ergo.plain_port, "bob").await;
    bob.send("JOIN #test").await;
    bob.expect("JOIN").await;
    let (tx, mut rx, flush) = hirc_core::conn::spawn(alice(&ergo, "printf hunter22"), Some(db.clone()));
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    for t in ["m1", "m2", "m3"] {
        bob.send(&format!("PRIVMSG #test :{t}")).await;
    }
    next_matching(&mut rx, |e| line_in(e, "#test").filter(|l| l.text == "m3")).await;
    tx.send(Command::Disconnect { network: "test".into(), reason: None }).unwrap();
    next_matching(&mut rx, |e| matches!(e, Event::Status { status: ConnStatus::Offline, .. }).then_some(())).await;
    bob.expect("QUIT").await;
    bob.send("PRIVMSG #test :m4").await;
    bob.send("PING :sent").await;
    bob.expect("PONG").await;
    // Everything shown is written; then the first hirc goes away.
    assert!(tokio::task::spawn_blocking(move || flush.wait()).await.unwrap());
    drop(tx);

    let (_tx2, mut rx2, _flush2) = hirc_core::conn::spawn(alice(&ergo, "printf hunter22"), Some(db.clone()));
    // Before any connection: the cached page.
    let first = next_matching(&mut rx2, |e| Some(e.clone())).await;
    let Event::History { target: Target::Channel(c), lines, .. } = &first else { panic!("first event {first:?}") };
    assert_eq!(c, "#test");
    assert_eq!(said(lines), ["m1", "m2", "m3"]);
    assert!(lines.iter().all(|l| l.replayed), "cached lines are history, not news: {lines:?}");
    // Then the server's pages: only what came after.
    let mut gap = Vec::new();
    while !gap.iter().any(|t| t == "m4") {
        let (lines, _) = page(&mut rx2, "#test").await;
        gap.extend(said(&lines));
    }
    assert_eq!(gap, ["m4"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn reactions_and_replies_go_both_ways_and_come_back_in_history() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let mut bob = Raw::connect(ergo.plain_port, "bob").await;
    bob.send("CAP REQ :message-tags").await;
    bob.expect("ACK").await;
    bob.send("JOIN #test").await;
    bob.expect("JOIN").await;
    let (tx, mut rx) = net(alice(&ergo, "printf hunter22"));
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    bob.send("PRIVMSG #test :lunch?").await;
    let m1 = next_matching(&mut rx, |e| line_in(e, "#test").filter(|l| l.text == "lunch?").and_then(|l| l.msgid)).await;
    let react = |emoji: &str, add: bool| Command::React { network: "test".into(), target: "#test".into(), parent: m1.clone(), emoji: emoji.into(), add };
    let reaction = |nick: &'static str, emoji: &'static str, add: bool| {
        let m1 = m1.clone();
        move |e: &Event| {
            matches!(e, Event::Reaction { parent, nick: n, emoji: em, add: a, .. } if *parent == m1 && n == nick && em == emoji && *a == add).then_some(())
        }
    };

    // Ours goes out and comes back on its echo.
    tx.send(react("🎉", true)).unwrap();
    let got = bob.expect("TAGMSG #test").await;
    assert!(got.contains("+draft/react=🎉") && got.contains(&format!("+draft/reply={m1}")), "{got}");
    next_matching(&mut rx, reaction("alice", "🎉", true)).await;

    // Theirs comes in, and goes again.
    bob.send(&format!("@+draft/react=👍;+draft/reply={m1} TAGMSG #test")).await;
    next_matching(&mut rx, reaction("bob", "👍", true)).await;
    bob.send(&format!("@+draft/unreact=👍;+draft/reply={m1} TAGMSG #test")).await;
    next_matching(&mut rx, reaction("bob", "👍", false)).await;

    // A reply.
    tx.send(Command::Reply { network: "test".into(), target: "#test".into(), parent: m1.clone(), text: "bob: the usual".into() }).unwrap();
    let got = bob.expect("PRIVMSG #test :bob: the usual").await;
    assert!(got.contains(&format!("+draft/reply={m1}")), "{got}");
    let echo = next_matching(&mut rx, |e| line_in(e, "#test").filter(|l| l.text == "bob: the usual")).await;
    assert_eq!(echo.reply_to.as_deref(), Some(m1.as_str()));

    // A new hirc (no cache) gets it all back from history: the reply
    // with its parent, and the reactions as they stand.
    tx.send(Command::Disconnect { network: "test".into(), reason: None }).unwrap();
    next_matching(&mut rx, |e| matches!(e, Event::Status { status: ConnStatus::Offline, .. }).then_some(())).await;
    bob.expect("QUIT").await;
    drop(tx);
    let (_tx, mut rx) = net(alice(&ergo, "printf hunter22"));
    let mut store = hirc_core::store::Store::new(["test".to_owned()]);
    // The page goes into the store too, so the parent line is there; then
    // what follows it, until the window is filled.
    applied_until(&mut rx, &mut store, |e| matches!(e, Event::History { target, .. } if target.name().is_some_and(|n| n.eq_ignore_ascii_case("#test")))).await;
    applied_until(&mut rx, &mut store, |e| matches!(e, Event::Filled { target, .. } if target.name().is_some_and(|n| n.eq_ignore_ascii_case("#test")))).await;
    // The page's reactions follow its lines and `Filled`, in the order they
    // were made: the last is bob taking his back.
    applied_until(&mut rx, &mut store, |e| matches!(e, Event::Reaction { nick, add: false, .. } if nick == "bob")).await;
    let buf = store.networks[0].buffers.iter().find(|b| b.target.name() == Some("#test")).unwrap();
    assert!(buf.lines.iter().any(|l| l.reply_to.as_deref() == Some(m1.as_str())), "{:?}", buf.lines);
    assert_eq!(buf.reactions(&m1), [("🎉", vec!["alice"])]);
}

/// What `/oper` sends, as typed, is what Ergo takes: a password, one with
/// a space in it, and a refusal for a wrong or missing one. Each try is its
/// own client, since Ergo makes one wait 10s after a refused OPER.
#[tokio::test(flavor = "multi_thread")]
async fn oper_logs_in_and_is_refused_as_ergo_says() {
    use hirc_core::command::{Input, parse};
    let ergo = Ergo::start();
    // Ergo's answer in the server window: 381, or 491 for any refusal.
    let oper = async |nick: &str, typed: &str| {
        let mut config = carol(&ergo);
        config.servers.get_mut("test").unwrap().nickname = nick.into();
        let (tx, mut rx) = net(config);
        next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
        let Ok(Input::Send(cmd)) = parse(typed, "test", None) else { panic!("{typed} is not a send") };
        tx.send(cmd).unwrap();
        next_matching(&mut rx, |e| match e {
            Event::Line { target: Target::Server, line, .. } if line.text.contains("operator") || line.text.starts_with("OPER") => Some(line.text.clone()),
            _ => None,
        })
        .await
    };
    assert!(oper("o1", "/oper tester wrong").await.starts_with("OPER failed"));
    // No password is a certfp login to Ergo, not too few parameters (461):
    // refused here only because the client has no certificate.
    assert!(oper("o2", "/oper tester").await.starts_with("OPER failed"));
    assert!(oper("o3", "/oper spacey two words").await.contains("You are now an IRC operator"));
    assert!(oper("o4", "/oper tester operpass").await.contains("You are now an IRC operator"));
}

#[tokio::test]
async fn whois_answers_in_the_window_that_asked() {
    use hirc_core::command::{Input, parse};
    let ergo = Ergo::start();
    let (tx, mut rx) = net(carol(&ergo));
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    let Ok(Input::Send(cmd)) = parse("/whois carol", "test", Some("#test")) else { panic!("not a send") };
    tx.send(cmd).unwrap();
    let here = Target::Channel("#test".into());
    // Ergo's 311 first; its 318 shows nothing, so the 319 (channels) must
    // arrive in #test too, as a sentence.
    let user = next_matching(&mut rx, |e| match e {
        Event::Line { target, line, .. } if *target == here && line.text.starts_with("carol is ") && line.text.contains('@') => Some(line.text.clone()),
        _ => None,
    })
    .await;
    assert!(user.starts_with("carol is "), "{user}");
    let chans = next_matching(&mut rx, |e| match e {
        Event::Line { target, line, .. } if *target == here && line.text.starts_with("carol is in ") => Some(line.text.clone()),
        Event::Line { target: Target::Server, line, .. } if line.text.contains("End of") => panic!("the end showed: {}", line.text),
        _ => None,
    })
    .await;
    assert!(chans.contains("#test"), "{chans}");
}

/// alice on TLS with her password, and certificates kept in `certs`.
fn alice_with_certs(ergo: &Ergo, certs: &std::path::Path) -> Config {
    let mut config = alice(ergo, "printf hunter22");
    config.certs = Some(certs.to_owned());
    config
}

fn server_text(e: &Event, has: &str) -> Option<String> {
    match e {
        Event::Line { line, .. } if line.text.contains(has) => Some(line.text.clone()),
        _ => None,
    }
}

/// A line from NickServ (not our own to it) containing `has`.
fn from_nickserv(e: &Event, has: &str) -> Option<String> {
    match e {
        Event::Line { line, .. } if line.nick.as_deref().is_some_and(|n| n.eq_ignore_ascii_case("NickServ")) && line.text.contains(has) => {
            Some(line.text.clone())
        }
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cert_is_made_added_and_logs_in_by_external() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let certs = tempfile::tempdir().unwrap();
    let (tx, mut rx) = net(alice_with_certs(&ergo, certs.path()));
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    tx.send(Command::Cert { network: "test".into(), window: None, action: CertAction::Show }).unwrap();
    let fp = next_matching(&mut rx, |e| server_text(e, "Fingerprint: ")).await.trim_start_matches("Fingerprint: ").to_owned();
    // NickServ answers the CERT ADD that /cert sent. (hirc's own lines and
    // our echo of the command name the fingerprint too, so they prove nothing.)
    next_matching(&mut rx, |e| from_nickserv(e, "successfully added")).await;
    tx.send(Command::Reconnect { network: "test".into() }).unwrap();
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
    tx.send(Command::Cert { network: "test".into(), window: None, action: CertAction::Show }).unwrap();
    next_matching(&mut rx, |e| server_text(e, "In use: logged in with it.")).await;
    // Ergo sees the same fingerprint (WHOIS 276).
    tx.send(Command::Whois { network: "test".into(), nick: "alice".into(), window: None }).unwrap();
    next_matching(&mut rx, |e| server_text(e, &format!("fingerprint {fp}"))).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_cert_falls_back_to_the_password() {
    let ergo = Ergo::start();
    register_account(ergo.plain_port, "alice", "hunter22").await;
    let certs = tempfile::tempdir().unwrap();
    hirc_core::cert::make(&hirc_core::cert::file_in(certs.path(), "test"), "alice").unwrap();
    let (_tx, mut rx) = net(alice_with_certs(&ergo, certs.path()));
    next_matching(&mut rx, |e| server_text(e, "refused the certificate")).await;
    next_matching(&mut rx, |e| matches!(e, Event::Joined { channel, .. } if channel == "#test").then_some(())).await;
}
