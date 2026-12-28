//! One server's protocol state machine. No sockets: a line goes in, and
//! lines to send plus events for the UI come out. All registration, CAP
//! and routing logic lives here so it can be unit-tested; `conn` just
//! moves bytes.

use crate::batch::{self, Batches};
use crate::cache::{self, Above, Below, Entry};
use crate::caps::{self, Caps};
use crate::event::{Command, ConnStatus, Event, PeerChange, Target};
use crate::history::{self, Anchor, Book, Kind, Request};
use crate::isupport::Isupport;
use crate::multiline::{self, Limits};
use crate::proto::Message;
use crate::store::{Delivery, Line, LineKind};
use crate::{bridge, playback, sasl, services, split, whois};
use chrono::{DateTime, TimeDelta, Utc};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

/// The read-marker cap.
const READ_MARKER: &str = "draft/read-marker";

#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    Send(Message),
    Event(Event),
    /// Close and don't reconnect until the user asks (bad password).
    Stop(String),
    /// The user quit: close and don't reconnect until they ask.
    Quit,
    /// The server has no history before the oldest line held for this
    /// target: its window ended, which is not the start of history. The
    /// network task reads the cache past its breaks, and says "start"
    /// only when the cache has nothing older either (`conn::resolve`).
    /// Only said while keeping a cache.
    CacheOlder(String),
    /// We joined this channel, no server history will fill it, and its
    /// window holds nothing: the network task opens it on the cache's
    /// latest page (`conn::resolve`). A bouncer joins us to channels the
    /// config doesn't name, so the cache didn't seed them. Only said
    /// while keeping a cache.
    CacheLatest(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct SaslPlain {
    pub username: String,
    pub password: String,
}

/// The client certificate this connection presents, for SASL EXTERNAL
/// and for `/cert`'s report. Never the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentedCert {
    pub path: PathBuf,
    pub fingerprint: String,
}

/// How this connection logged in to an account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Login {
    #[default]
    None,
    External,
    Plain,
    /// The certificate was refused, so the password was used.
    PlainAfterRefusal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mech {
    External,
    Plain,
}

/// A server's settings with every password already looked up.
#[derive(Clone, Default)]
pub struct SessionConfig {
    pub nickname: String,
    pub alt_nicks: Vec<String>,
    pub username: String,
    pub realname: String,
    pub password: Option<String>,
    pub sasl: Option<SaslPlain>,
    /// `"#chan"` or `"#chan key"`.
    pub channels: Vec<String>,
    /// Relay bots whose lines are unwrapped to their authors (`bridge`).
    pub bridges: Vec<String>,
    /// Ask the server for history (the config's `chathistory`).
    pub chathistory: bool,
    /// Lines per history page as configured (`history_page_size`).
    pub history_page: Option<usize>,
    /// The bouncer replays what this client missed as it attaches, timed
    /// but unasked and unbatched: IRCCloud's, given a client id.
    pub self_replays: bool,
    /// Presented on this connection (TLS only).
    pub cert: Option<PresentedCert>,
    /// Show the joins, parts and quits a reconnect brings: our own rejoin
    /// of each channel, and those in the history that fills the gap
    /// (`reconnect_joins`). Off, they are left out.
    pub reconnect_joins: bool,
}

impl std::fmt::Debug for SaslPlain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaslPlain").field("username", &self.username).field("password", &"<redacted>").finish()
    }
}

impl std::fmt::Debug for SessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let password = self.password.as_ref().map(|_| "<redacted>");
        f.debug_struct("SessionConfig")
            .field("nickname", &self.nickname)
            .field("alt_nicks", &self.alt_nicks)
            .field("username", &self.username)
            .field("realname", &self.realname)
            .field("password", &password)
            .field("sasl", &self.sasl)
            .field("channels", &self.channels)
            .field("bridges", &self.bridges)
            .field("chathistory", &self.chathistory)
            .field("history_page", &self.history_page)
            .field("self_replays", &self.self_replays)
            .field("cert", &self.cert)
            .field("reconnect_joins", &self.reconnect_joins)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reg {
    /// Waiting for the last CAP LS line.
    CapLs,
    /// Waiting for this many ACK/NAK replies.
    CapReq(usize),
    Sasl(Mech),
    /// CAP END sent, waiting for 001.
    Registering,
    Done,
}

pub struct Session {
    network: String,
    cfg: SessionConfig,
    nick: String,
    alt: usize,
    reg: Reg,
    caps: Caps,
    isupport: Isupport,
    /// Lowercased channel -> (channel as the server spelled it, lowercased
    /// nick -> nick as last spelled), to route QUIT and NICK and to tell
    /// the UI who is there.
    members: HashMap<String, (String, HashMap<String, String>)>,
    /// Channels whose members changed while handling this line:
    /// lowercased -> as the server spelled it.
    members_changed: BTreeMap<String, String>,
    seq: u64,
    /// SASL finished (903/907) on this connection.
    authed: bool,
    /// How SASL logged us in.
    login: Login,
    /// The certificate was refused and the password tried.
    refused: bool,
    /// The account the server says we are logged in to (900/901).
    account: Option<String>,
    /// The server's `ERROR` text: why it is about to close the connection.
    closing: Option<String>,
    /// `draft/multiline` batches still arriving, by ref, oldest first.
    incoming: Vec<(String, Incoming)>,
    /// Every open batch: how they nest, and the labels they answer.
    batches: Batches,
    /// History pages arriving, by batch ref.
    pages: HashMap<String, Page>,
    /// The history request out for each lowercased target
    /// (`history::TARGETS` for TARGETS): one at a time.
    inflight: HashMap<String, Inflight>,
    /// Our labels, to the in-flight key each answers.
    labels: HashMap<String, String>,
    label_seq: u64,
    /// What history is held per target. The network task carries it from
    /// one connection to the next.
    book: Book,
    /// Registration finished (end of MOTD) and open queries were synced.
    synced: bool,
    /// Lowercased targets whose gap (since the newest line held) is still
    /// being filled, with the newest live line seen meanwhile. Until the
    /// gap closes, live lines don't move the book's newest past it, so a
    /// fill cut off is asked for again by the next connection.
    gaps: HashMap<String, Option<Anchor>>,
    /// Lowercased targets whose page before gave up on this connection:
    /// asking again would only fail again.
    gave_up: HashSet<String>,
    /// `Older` for a target that had a request out, or that came before
    /// registration ended, by lowercased target: sent once that request
    /// is done (or at `sync`).
    queued_older: HashMap<String, String>,
    /// A request that met one in flight for its target, by lowercased
    /// target: sent as asked once that one is done, never dropped.
    queued: HashMap<String, (String, Kind)>,
    /// Lowercased targets whose server history ended on this connection
    /// (an empty or short page before, while keeping a cache): what is
    /// older comes from the cache alone.
    ended: HashSet<String>,
    /// Names (with their latest activity) in TARGETS answers still
    /// arriving, by batch ref.
    found: HashMap<String, Vec<Found>>,
    /// When this connection's discovery began: once its TARGETS are all
    /// answered, every target busy until then has been found.
    discovering: Option<DateTime<Utc>>,
    /// TARGETS requests sent on this connection (`MAX_TARGETS_PAGES`).
    targets_pages: usize,
    /// Numbers the batches we send, so each ref is new on the connection.
    batch_seq: u64,
    /// The multiline limits last told to the UI.
    multiline_said: Option<Limits>,
    /// Whether `Event::Tags` last said message-tags on.
    tags_said: bool,
    /// Runs of lines for the history cache, each saying how it meets what
    /// the cache holds; `None` when there is no cache.
    keep: Option<Vec<Entry>>,
    /// Per lowercased target, what the next live line follows on from in
    /// the cache. Absent: not known (a gap opened, a new connection).
    tail: HashMap<String, Tail>,
    /// Once this connection's `PLAY` is out: when it asked, by our clock
    /// (or its `<t>`, if that is later). Without batches, a line timed at
    /// or before this is ZNC's replay: ZNC sends no brackets to a client
    /// with server-time, and replays buffer by buffer, not in time order.
    /// Approximate, by one-way latency plus clock skew.
    play: Option<DateTime<Utc>>,
    /// While this connection's `PLAY` is unanswered (until ZNC's `PONG` to
    /// the `PING` after it): the newest line seen meanwhile, live or
    /// replayed, per lowercased target, with its name and whether it is a
    /// query. They don't move the book's newest until the whole replay is
    /// in: `PLAY` asks every buffer from one time, the newest held
    /// anywhere, and ZNC replays buffer by buffer, so a `PLAY` cut off by
    /// a drop (even between two buffers' batches) is asked again from the
    /// same second, not from past lines it never got.
    playing: Option<HashMap<String, (String, bool, Anchor)>>,
    /// Identical lines in one millisecond so far, per stream (live, loose
    /// replay, or a batch) and target: the run at the newest millisecond
    /// seen there, by `msgid::made_up`, for `stamped` to number them.
    alike: HashMap<(String, String), Run>,
    /// WHOIS asked and not yet ended, by nick (lowercase): the window its
    /// replies show in.
    whois: HashMap<String, Target>,
    /// Channels (lowercase) we were in when a connection ended and haven't
    /// rejoined since: our JOIN back into one is a reconnect's, not news.
    rejoining: HashSet<String>,
}

/// The live end of a target, as the cache holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Tail {
    /// The newest line kept there.
    At(String),
    /// A line shown since then that the cache can't keep: the next one
    /// kept doesn't follow on, whatever a page says later.
    Hole,
    /// The newest line of a replay that came after a hole. The replay is
    /// from before the hole, so more of it follows on from this line, but
    /// a live line doesn't.
    Behind(String),
}

/// A name in a TARGETS answer, and when it was last busy.
type Found = (String, Option<DateTime<Utc>>);

/// A `draft/multiline` batch being received: one message once it closes.
#[derive(Debug)]
struct Incoming {
    /// `BATCH +ref draft/multiline <target>`: the message's sender, and its
    /// time and msgid when the server tags them here.
    open: Message,
    lines: Vec<Message>,
    /// The history page this batch is part of, if any.
    history: Option<String>,
}

/// The millisecond of a run of lines in one stream and target, and how
/// many of each (by `msgid::made_up`) it has had.
type Run = (Option<DateTime<Utc>>, HashMap<String, u32>);

/// A page of history being received (a `chathistory` batch).
#[derive(Debug)]
struct Page {
    /// The target the batch names.
    target: String,
    /// The label it answers.
    label: Option<String>,
    lines: Vec<Line>,
    /// Messages in it, shown or not (a multiline batch is one). The limit
    /// counts these, so a page with `limit` of them may have more after it.
    items: usize,
    /// Items kept at most; past it they are counted, not kept.
    cap: usize,
    first: Option<Anchor>,
    last: Option<Anchor>,
    /// ZNC's buffer playback (`znc.in/playback`), not a CHATHISTORY page.
    playback: bool,
    /// Reactions in the page, which follow its lines out.
    reactions: Vec<Event>,
}

#[derive(Clone, Debug)]
struct Inflight {
    request: Request,
    /// Asked again by time after the server couldn't find the msgid.
    retried: bool,
    /// Sent by time (`by_time`), as the server's MSGREFTYPES was then:
    /// what its answer or FAIL is read against, whatever 005 comes later.
    by_time: bool,
}

fn send<I, S>(command: &str, params: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    Output::Send(Message::new(command, params))
}

fn last(msg: &Message) -> &str {
    msg.params.last().map_or("", String::as_str)
}

/// `msg`'s `time` tag, when it has one that parses.
fn server_time(msg: &Message) -> Option<DateTime<Utc>> {
    msg.tag("time").and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&Utc))
}

/// A request as a server that names messages only by time is asked. A
/// page from a line we hold starts a millisecond past it: BEFORE and
/// AFTER by time are strict, and a burst can share one millisecond, so
/// from that line's own time the rest of its burst would be skipped.
/// `finish_page` cuts the lines this repeats, at the anchor's msgid. A
/// made-up msgid is never in the page, so nothing could be cut: from one
/// (a cache from a time without chathistory) the page is strict, and
/// `finish_page` claims no join across what it may skip.
fn by_time(kind: &Kind) -> Kind {
    let past = TimeDelta::milliseconds(1);
    match kind {
        Kind::Before(a) if a.server_msgid().is_some() => Kind::Before(Anchor { msgid: None, time: a.time + past }),
        Kind::Before(a) => Kind::Before(a.by_time()),
        Kind::After(a) if a.server_msgid().is_some() => Kind::After(Anchor { msgid: None, time: a.time - past }),
        Kind::After(a) => Kind::After(a.by_time()),
        k => k.clone(),
    }
}

/// Nothing in `out` carries a made-up msgid to the server: not a
/// CHATHISTORY or MARKREAD anchor, not a tag. Only those two commands'
/// params are checked, because a PRIVMSG's text is the user's to say
/// anything in.
fn safe_to_send(out: &[Output]) -> bool {
    out.iter().all(|o| match o {
        Output::Send(m) => {
            let anchors = matches!(m.command.as_str(), "CHATHISTORY" | "MARKREAD");
            let anchor = anchors && m.params.iter().any(|p| p.strip_prefix("msgid=").is_some_and(crate::msgid::is_made_up));
            !anchor && !m.tags.iter().any(|(_, v)| v.as_deref().is_some_and(crate::msgid::is_made_up))
        }
        _ => true,
    })
}

// The event lines' words, shared by the live handlers and by replay, so a
// replayed event reads as its live copy did.

fn join_text(nick: &str) -> String {
    format!("{nick} joined")
}

fn part_text(nick: &str, reason: Option<&str>) -> String {
    match reason.filter(|r| !r.is_empty()) {
        Some(r) => format!("{nick} left ({r})"),
        None => format!("{nick} left"),
    }
}

fn kick_text(victim: &str, by: &str, reason: Option<&str>) -> String {
    match reason.filter(|r| !r.is_empty()) {
        Some(r) => format!("{victim} was kicked by {by} ({r})"),
        None => format!("{victim} was kicked by {by}"),
    }
}

fn quit_text(nick: &str, reason: &str) -> String {
    if reason.is_empty() { format!("{nick} quit") } else { format!("{nick} quit ({reason})") }
}

fn nick_text(old: &str, new: &str) -> String {
    format!("{old} is now known as {new}")
}

fn topic_text(by: &str, topic: &str) -> String {
    format!("{by} changed the topic to: {topic}")
}

fn mode_text(by: &str, modes: &str) -> String {
    format!("{by} set mode {modes}")
}

/// What `/cert` found or did, for `Session::cert_report` to tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CertOutcome {
    Made {
        path: PathBuf,
        fingerprint: String,
    },
    Have {
        path: PathBuf,
        fingerprint: String,
    },
    Configured {
        path: PathBuf,
        fingerprint: String,
    },
    ConfirmFirst,
    ConfiguredNoNew,
    /// No known place for certificates (tests, snapshots).
    NoPlace,
    Failed(String),
}

impl Session {
    pub fn new(network: &str, cfg: SessionConfig) -> Session {
        let wanted = if cfg.chathistory { caps::WANTED } else { caps::WITHOUT_PLAYBACK };
        Session {
            network: network.to_owned(),
            nick: cfg.nickname.clone(),
            cfg,
            alt: 0,
            reg: Reg::CapLs,
            caps: Caps::new(wanted),
            isupport: Isupport::default(),
            members: HashMap::new(),
            members_changed: BTreeMap::new(),
            seq: 0,
            authed: false,
            login: Login::None,
            refused: false,
            account: None,
            closing: None,
            incoming: Vec::new(),
            batches: Batches::default(),
            pages: HashMap::new(),
            inflight: HashMap::new(),
            labels: HashMap::new(),
            label_seq: 0,
            book: Book::default(),
            synced: false,
            gaps: HashMap::new(),
            gave_up: HashSet::new(),
            queued_older: HashMap::new(),
            queued: HashMap::new(),
            ended: HashSet::new(),
            found: HashMap::new(),
            discovering: None,
            targets_pages: 0,
            batch_seq: 0,
            multiline_said: None,
            tags_said: false,
            keep: None,
            tail: HashMap::new(),
            play: None,
            playing: None,
            alike: HashMap::new(),
            whois: HashMap::new(),
            rejoining: HashSet::new(),
        }
    }

    /// Why the server said it is closing the connection (its `ERROR`),
    /// the reason to show once the socket closes.
    pub fn closing(&self) -> Option<&str> {
        self.closing.as_deref()
    }

    pub fn login(&self) -> Login {
        self.login
    }

    pub fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }

    pub fn caps(&self) -> &Caps {
        &self.caps
    }

    pub fn nick(&self) -> &str {
        &self.nick
    }

    /// Start from what earlier connections (or the cache) hold.
    pub fn with_book(mut self, book: Book) -> Session {
        self.book = book;
        self
    }

    /// Channels we were in on an earlier connection: joining one again is
    /// a reconnect's rejoin, shown only with `reconnect_joins`.
    pub fn rejoining<'a>(mut self, channels: impl IntoIterator<Item = &'a String>) -> Session {
        self.rejoining.extend(channels.into_iter().map(|c| c.to_ascii_lowercase()));
        self
    }

    /// What this session holds, for the next connection.
    pub fn take_book(&mut self) -> Book {
        std::mem::take(&mut self.book)
    }

    pub fn book(&self) -> &Book {
        &self.book
    }

    /// Lines per history page: the configured size, capped by the server.
    pub fn page(&self) -> usize {
        history::page_size(self.cfg.history_page, self.isupport.chathistory)
    }

    /// Older lines for `target` from the cache, shown as a page of history.
    /// They are older than the oldest held, so only the oldest moves (on a
    /// tie in time too: they were stored before it), and the next page
    /// starts before them. Not a server page: no request, gap or queued
    /// `Older` is touched.
    pub fn cached(&mut self, target: &str, lines: Vec<Line>) -> Vec<Output> {
        let query = !self.isupport.is_channel(target);
        let first = lines.first().map(Anchor::of);
        // Nothing held yet: the page is all there is, both ends.
        let last = lines.last().map(Anchor::of).filter(|_| self.book.newest(target).is_none());
        if first.is_some() {
            self.book.reach(target, query, first.as_ref(), last.as_ref());
        }
        vec![self.page_event(target, lines, false, true)]
    }

    /// Say what to write to the history cache, through `kept`.
    pub fn keeping(mut self) -> Session {
        self.keep = Some(Vec::new());
        self
    }

    /// The runs for the history cache since last asked. Only this session
    /// knows how each meets what is held: a page after follows on from
    /// where it was asked from, a page before reaches up to it, a live line
    /// follows the last one; anything else (a page nobody asked for, one
    /// cut off, the latest page of a window with nothing held) is a break.
    pub fn kept(&mut self) -> Vec<Entry> {
        self.keep.as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn keep_run(&mut self, target: &str, lines: &[Line], below: Below, above: Above, older: bool) {
        let target = self.dest(target);
        if let Some(keep) = &mut self.keep
            && !lines.is_empty()
        {
            keep.push(Entry { network: self.network.clone(), target, lines: lines.to_vec(), below, above, older });
        }
    }

    /// A live line goes to the cache following the last one kept. One the
    /// cache can't keep (ours, on a server without echo-message, has no
    /// msgid) is a hole: the next line kept is a break.
    fn keep_live(&mut self, target: &Target, line: &Line) {
        let Some(name) = target.name() else { return };
        let key = name.to_ascii_lowercase();
        if let (true, Some(id)) = (cache::cacheable(target, line), &line.msgid) {
            let below = match self.tail.get(&key) {
                Some(Tail::At(prev)) => Below::Joins(prev.clone()),
                Some(Tail::Hole | Tail::Behind(_)) | None => Below::Breaks,
            };
            if let Some(keep) = &mut self.keep {
                keep.push(Entry { network: self.network.clone(), target: target.clone(), lines: vec![line.clone()], below, above: Above::Leave, older: false });
            }
            self.tail.insert(key, Tail::At(id.clone()));
        } else if line.msgid.is_none() && line.delivery == Delivery::Sent && !line.boundary {
            // Behind a hole already: a replay still goes on from its line.
            if !matches!(self.tail.get(&key), Some(Tail::Behind(_))) {
                self.tail.insert(key, Tail::Hole);
            }
        }
    }

    /// The live end of `target` is `msgid`, unless something is known of
    /// it already: a line kept since, or a hole, which a page never fills.
    fn tail_unless_known(&mut self, target: &str, msgid: Option<String>) {
        if let Some(id) = msgid {
            self.tail.entry(target.to_ascii_lowercase()).or_insert(Tail::At(id));
        }
    }

    /// History can't come from this server: the user turned it off, or it
    /// registered us without it. The cache is all the history there is.
    pub fn history_off(&self) -> bool {
        !self.cfg.chathistory || (self.reg == Reg::Done && !self.history_on())
    }

    /// The server has nothing before the oldest held for `target` on this
    /// connection: older lines come from the cache, read past its breaks.
    pub fn server_ended(&self, target: &str) -> bool {
        self.ended.contains(&target.to_ascii_lowercase())
    }

    /// What the server said it supports, as of this connection.
    pub fn isupport(&self) -> &Isupport {
        &self.isupport
    }

    /// The first lines of a fresh connection. PASS goes first: bouncers
    /// such as IRCCloud read it before anything else.
    pub fn start(&mut self) -> Vec<Output> {
        self.reg = Reg::CapLs;
        self.caps.reset();
        self.isupport = Isupport::default();
        // A session used for another connection (`conn` makes a new one,
        // given `rejoining`): kept across connections that end first.
        self.rejoining.extend(self.members.keys().cloned());
        self.members.clear();
        self.members_changed.clear();
        self.nick = self.cfg.nickname.clone();
        self.alt = 0;
        self.authed = false;
        self.login = Login::None;
        self.refused = false;
        self.account = None;
        self.incoming.clear();
        self.batches.clear();
        self.pages.clear();
        self.inflight.clear();
        self.labels.clear();
        self.synced = false;
        self.gaps.clear();
        self.gave_up.clear();
        self.queued_older.clear();
        self.queued.clear();
        self.ended.clear();
        self.found.clear();
        self.discovering = None;
        self.targets_pages = 0;
        self.multiline_said = None;
        self.tags_said = false;
        self.tail.clear();
        self.play = None;
        self.playing = None;
        self.alike.clear();
        // A query's lines can come before registration ends and its gap is
        // asked for: until then they wait, as they would in an open gap.
        for q in self.book.queries() {
            if self.book.newest(&q).is_some() && !services::is_service(&q) {
                self.gaps.insert(q.to_ascii_lowercase(), None);
            }
        }
        let mut out = Vec::new();
        if let Some(p) = &self.cfg.password {
            out.push(send("PASS", [p.as_str()]));
        }
        out.push(send("CAP", ["LS", "302"]));
        out.push(send("NICK", [self.nick.as_str()]));
        out.push(send("USER", [self.cfg.username.as_str(), "0", "*", self.cfg.realname.as_str()]));
        out
    }

    /// The connection is gone: a multiline batch that never closed is
    /// shown with the lines it got, rather than lost, but not as the
    /// message it names: without its msgid it is neither held history nor
    /// cached, so the gap fill brings it whole (and the store swaps it in).
    pub fn end(&mut self, now: DateTime<Utc>) -> Vec<Output> {
        let mut out = Vec::new();
        for (_, batch) in std::mem::take(&mut self.incoming) {
            self.finish(batch, false, now, &mut out);
        }
        // Pages cut off by the drop: what came is still history.
        for (_, mut page) in std::mem::take(&mut self.pages) {
            let reactions = std::mem::take(&mut page.reactions);
            self.finish_page(page, true, &mut out);
            out.extend(reactions.into_iter().map(Output::Event));
        }
        self.note(&out);
        out
    }

    /// What one multiline batch may hold, while the server takes them.
    pub fn multiline(&self) -> Option<Limits> {
        let on = ["batch", "message-tags", multiline::CAP].iter().all(|c| self.caps.is_enabled(c));
        if on { self.caps.value(multiline::CAP).and_then(Limits::parse) } else { None }
    }

    pub fn handle(&mut self, msg: Message, now: DateTime<Utc>) -> Vec<Output> {
        let mut out = Vec::new();
        // The burst ends at the MOTD's end, or, from a server that sends
        // none (some bouncers), at its first PING or our first JOIN.
        let burst_over = match msg.command.as_str() {
            "376" | "422" | "PING" => true,
            "JOIN" => msg.nick().is_some_and(|n| self.is_me(n)),
            _ => false,
        };
        self.dispatch(msg, now, &mut out);
        if burst_over && self.reg == Reg::Done && !self.synced {
            self.synced = true;
            self.sync(now, &mut out);
        }
        self.members_out(&mut out);
        self.note(&out);
        // Never with `out` in the message: it can hold AUTHENTICATE.
        debug_assert!(safe_to_send(&out), "a made-up msgid was about to go to the server");
        out
    }

    /// Each channel whose members changed on this line, as one
    /// `Event::Members` with them all (empty once we have left).
    fn members_out(&mut self, out: &mut Vec<Output>) {
        for (key, spelled) in std::mem::take(&mut self.members_changed) {
            let (channel, nicks) = match self.members.get(&key) {
                Some((chan, m)) => {
                    let mut nicks: Vec<String> = m.values().cloned().collect();
                    nicks.sort_by_key(|n| n.to_ascii_lowercase());
                    (chan.clone(), nicks)
                }
                None => (spelled, Vec::new()),
            };
            out.push(Output::Event(Event::Members { network: self.network.clone(), channel, nicks }));
        }
    }

    fn dispatch(&mut self, msg: Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        if let Some(r) = msg.tag("batch").map(str::to_owned) {
            if matches!(msg.command.as_str(), "PRIVMSG" | "NOTICE")
                && let Some(i) = self.incoming.iter().position(|(k, _)| *k == r)
            {
                self.incoming[i].1.lines.push(msg);
                return;
            }
            // Inside a chathistory batch, however deep: history, not news.
            if msg.command != "BATCH"
                && let Some(h) = self.page_of(&r)
            {
                return self.replay(&h, &msg, true, now);
            }
            // One name in our TARGETS answer. Only as many as were asked for
            // are kept.
            if msg.command == "CHATHISTORY"
                && msg.params.first().map(String::as_str) == Some("TARGETS")
                && let Some(t) = self.within(&r, history::TARGETS_BATCH, &self.found)
                && let Some(name) = msg.params.get(1)
            {
                let limit = self.page();
                // `<time>`, though some servers write `timestamp=<time>`.
                let at = msg.params.get(2).map(|t| t.strip_prefix("timestamp=").unwrap_or(t));
                let at = at.and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&Utc));
                if let Some(list) = self.found.get_mut(&t)
                    && list.len() < limit
                {
                    list.push((name.clone(), at));
                }
                return;
            }
        }
        // Our PLAY, echoed back: not a line, and no `*playback` window.
        if self.play_echo(&msg) {
            return;
        }
        // ZNC's replay without batches: anything timed at or before our
        // PLAY is history.
        if self.loose_replay(&msg) {
            return self.replay_loose(&msg, now, out);
        }
        match msg.command.as_str() {
            "PING" => out.push(send("PONG", msg.params.clone())),
            "PONG" if self.playing.is_some() && msg.params.last().is_some_and(|t| t == playback::DONE) => self.played(),
            "CAP" => self.on_cap(&msg, out),
            "AUTHENTICATE" => self.on_authenticate(&msg, out),
            "903" | "907" if matches!(self.reg, Reg::Sasl(_)) => {
                self.authed = true;
                self.login = match (self.reg, self.refused) {
                    (Reg::Sasl(Mech::External), _) => Login::External,
                    (_, true) => Login::PlainAfterRefusal,
                    _ => Login::Plain,
                };
                self.end_cap(out);
            }
            "904" if self.reg == Reg::Sasl(Mech::External) => self.cert_refused(&msg, now, out),
            "902" | "904" | "905" | "906" => out.push(Output::Stop(format!("SASL authentication failed: {}", last(&msg)))),
            "900" => {
                self.account = msg.params.get(2).cloned();
                self.numeric(&msg, now, out);
            }
            "901" => {
                self.account = None;
                self.numeric(&msg, now, out);
            }
            "432" | "433" if self.reg != Reg::Done => match self.next_nick(msg.command == "433") {
                Some(n) => {
                    self.nick = n;
                    out.push(send("NICK", [self.nick.as_str()]));
                }
                None => out.push(Output::Stop("no usable nickname".into())),
            },
            "001" => self.on_welcome(&msg, now, out),
            "005" => self.isupport.apply(&msg.params),
            "PRIVMSG" | "NOTICE" => self.on_message(&msg, now, out),
            "JOIN" => self.on_join(&msg, now, out),
            "PART" => self.on_part(&msg, now, out),
            "KICK" => self.on_kick(&msg, now, out),
            "QUIT" => self.on_quit(&msg, now, out),
            "NICK" => self.on_nick(&msg, now, out),
            "TOPIC" => self.on_topic(&msg, now, out),
            "332" => {
                if let [_, chan, topic, ..] = msg.params.as_slice() {
                    out.push(Output::Event(Event::Topic { network: self.network.clone(), channel: chan.clone(), topic: Some(topic.clone()) }));
                }
            }
            "353" => self.on_names(&msg, out),
            // away-notify: someone in a channel we share went away or came back.
            "AWAY" => {
                if let Some(nick) = msg.nick().filter(|n| !self.is_me(n)) {
                    let reason = msg.params.first().filter(|r| !r.is_empty()).cloned();
                    out.push(self.peer(nick, PeerChange::Away(reason)));
                }
            }
            // RPL_AWAY: the reply to messaging someone who is away.
            "301" => {
                if let [_, nick, reason, ..] = msg.params.as_slice() {
                    out.push(self.peer(nick, PeerChange::Away(Some(reason.clone()))));
                }
                self.numeric(&msg, now, out);
            }
            "MODE" => self.on_mode(&msg, now, out),
            // No line of its own: the close follows, and its status line
            // gives this text as the reason.
            "ERROR" => self.closing = Some(last(&msg).to_owned()).filter(|t| !t.is_empty()),
            "BATCH" => self.on_batch(&msg, now, out),
            "FAIL" if msg.params.first().map(String::as_str) == Some("CHATHISTORY") => self.on_fail(&msg, now, out),
            "ACK" => self.on_ack(&msg, out),
            // draft/read-marker: where the user has read up to (`*`: nowhere yet).
            "MARKREAD" => {
                if let [target, at, ..] = msg.params.as_slice() {
                    out.push(Output::Event(Event::ReadMarker { network: self.network.clone(), target: self.dest(target), time: history::parse_timestamp(at) }));
                }
            }
            // The end of NAMES: the list is whole, so it goes up.
            "366" => {
                if let Some(chan) = msg.params.get(1)
                    && let Some((spelled, _)) = self.members.get(&chan.to_ascii_lowercase())
                {
                    self.members_changed.insert(chan.to_ascii_lowercase(), spelled.clone());
                }
            }
            "TAGMSG" => out.extend(self.reaction(&msg, now).map(Output::Event)),
            c if c.len() == 3 && c.bytes().all(|b| b.is_ascii_digit()) => self.numeric(&msg, now, out),
            _ => {}
        }
    }

    /// A numeric with no handling of its own: its words, in the server
    /// window. A WHOIS reply reads as a sentence, in the window that asked.
    fn numeric(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let code = msg.command.as_str();
        let about = msg.params.get(1).map(|n| n.to_ascii_lowercase()).unwrap_or_default();
        let asked = self.whois.get(&about).cloned();
        if code == whois::END {
            self.whois.remove(&about);
        }
        // 401 and 402 answer more than WHOIS: only ours read as its.
        let reply = whois::REPLIES.contains(&code) && (asked.is_some() || !matches!(code, "401" | "402"));
        let text = if reply { whois::text(code, &msg.params) } else { Some(msg.params.get(1..).unwrap_or_default().join(" ")) };
        let Some(text) = text else { return };
        let line = self.line(msg, now, LineKind::Server, None, text, false);
        out.push(self.event_line(asked.unwrap_or(Target::Server), line));
    }

    /// Next nickname to try: alt_nicks in order, then (only when the nick
    /// is in use) up to 3 underscores. `None` when exhausted.
    fn next_nick(&mut self, in_use: bool) -> Option<String> {
        let alts = self.cfg.alt_nicks.len();
        let next = match self.cfg.alt_nicks.get(self.alt) {
            Some(n) => n.clone(),
            None if in_use && self.alt - alts < 3 => format!("{}_", self.nick),
            None => return None,
        };
        self.alt += 1;
        Some(next)
    }

    /// A `+draft/react` (or `+draft/unreact`) TAGMSG as the reaction it is,
    /// in the buffer the sender's PRIVMSG would go to. Anything else a
    /// TAGMSG carries (typing) is not one. A shortcode value shows as its
    /// emoji.
    fn reaction(&self, msg: &Message, now: DateTime<Utc>) -> Option<Event> {
        let to = msg.params.first()?;
        let from = msg.nick().filter(|_| msg.source.as_deref().is_some_and(|s| s.contains('!')))?;
        let parent = msg.tag("+draft/reply").filter(|p| !p.is_empty())?;
        let (emoji, add) = match (msg.tag("+draft/react"), msg.tag("+draft/unreact")) {
            (Some(e), _) => (e, true),
            (None, Some(e)) => (e, false),
            _ => return None,
        };
        // An emoji, not a message: bounded, one word, nothing unprintable.
        if emoji.is_empty() || emoji.len() > 64 || emoji.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        let own = self.is_me(from);
        let target = if self.isupport.is_channel(to) {
            Target::Channel(to.clone())
        } else if own {
            Target::Query(to.clone())
        } else {
            Target::Query(from.to_owned())
        };
        Some(Event::Reaction {
            network: self.network.clone(),
            target,
            parent: parent.to_owned(),
            emoji: crate::emoji::render(emoji).into_owned(),
            nick: from.to_owned(),
            add,
            time: server_time(msg).unwrap_or(now),
        })
    }

    fn on_cap(&mut self, msg: &Message, out: &mut Vec<Output>) {
        let list = last(msg).to_owned();
        match msg.params.get(1).map(String::as_str) {
            Some("LS") => {
                let last_line = self.caps.on_ls(&msg.params);
                if last_line && self.reg == Reg::CapLs {
                    self.request_caps(out);
                }
            }
            Some("ACK") => {
                self.caps.on_ack(&list);
                self.got_reply(out);
            }
            Some("NAK") => {
                self.caps.on_nak(&list);
                self.got_reply(out);
            }
            Some("NEW") => {
                self.caps.on_new(&list);
                for req in self.caps.to_request() {
                    out.push(send("CAP", ["REQ".to_owned(), req]));
                }
            }
            Some("DEL") => self.caps.on_del(&list),
            _ => {}
        }
        let limits = self.multiline();
        if limits != self.multiline_said {
            self.multiline_said = limits;
            out.push(Output::Event(Event::Multiline { network: self.network.clone(), limits }));
        }
        let tags = self.caps.is_enabled("message-tags");
        if tags != self.tags_said {
            self.tags_said = tags;
            out.push(Output::Event(Event::Tags { network: self.network.clone(), on: tags }));
        }
    }

    /// `BATCH +ref type ...` / `BATCH -ref`. Every batch is tracked (see
    /// `batch`); `draft/multiline` ones are collected into one message, and
    /// the lines of any other type are handled as they come.
    fn on_batch(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let Some(r) = msg.params.first() else { return };
        let (open, r) = match (r.strip_prefix('+'), r.strip_prefix('-')) {
            (Some(r), _) => (true, r.to_owned()),
            (_, Some(r)) => (false, r.to_owned()),
            _ => return,
        };
        // A close, or a ref opened again while its batch never closed: show
        // what it got.
        if let Some(i) = self.incoming.iter().position(|(k, _)| *k == r) {
            let (_, batch) = self.incoming.remove(i);
            self.finish(batch, true, now, out);
        }
        self.batches.close(&r);
        if let Some(mut page) = self.pages.remove(&r) {
            let reactions = std::mem::take(&mut page.reactions);
            self.finish_page(page, false, out);
            out.extend(reactions.into_iter().map(Output::Event));
        }
        if let Some(names) = self.found.remove(&r) {
            self.finish_targets(names, out);
        }
        if !open {
            return;
        }
        self.batches.open(msg);
        match msg.params.get(1).map(String::as_str) {
            // Collected even when the tracker is full (`batch::MAX_OPEN`),
            // so its page is found from the batch line's own `batch` tag.
            Some(multiline::CAP) => {
                let history = msg.tag("batch").and_then(|p| self.page_of(p));
                self.incoming.push((r, Incoming { open: msg.clone(), lines: Vec::new(), history }));
            }
            // A page even when the tracker is full, so its lines are never
            // news. Pages are bounded on their own, like open batches.
            Some(history::BATCH) if self.pages.len() < batch::MAX_OPEN => {
                let target = msg.params.get(2).cloned().unwrap_or_default();
                let label = self.batch_label(&r, msg);
                let cap = self.answers(label.as_deref(), &target).and_then(|k| self.inflight.get(&k)).map_or(0, |i| i.request.limit).max(self.page());
                self.pages.insert(r, Page { target, label, lines: Vec::new(), items: 0, cap, first: None, last: None, playback: false, reactions: Vec::new() });
            }
            // ZNC's buffer playback: history, whoever asked for it. Its ref
            // comes back on every replay of that buffer (closed above).
            Some(playback::BATCH) if self.pages.len() < batch::MAX_OPEN => {
                let target = msg.params.get(2).cloned().unwrap_or_default();
                let page = Page {
                    target,
                    label: None,
                    lines: Vec::new(),
                    items: 0,
                    cap: playback::MAX_LINES,
                    first: None,
                    last: None,
                    playback: true,
                    reactions: Vec::new(),
                };
                self.pages.insert(r, page);
            }
            // Only the answer to our TARGETS: anyone else's names open nothing.
            Some(history::TARGETS_BATCH) if self.found.len() < batch::MAX_OPEN => {
                let label = self.batch_label(&r, msg);
                if self.answers(label.as_deref(), history::TARGETS).is_some() {
                    self.found.insert(r, Vec::new());
                }
            }
            _ => {}
        }
    }

    /// A multiline batch's lines as the one message they are: `\n`
    /// between lines, continuations joined, the batch's sender and target,
    /// and its time and msgid (else the first line's). Cut off (not
    /// `whole`), its time only.
    fn finish(&mut self, batch: Incoming, whole: bool, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let Some(first) = batch.lines.first() else { return };
        let text = multiline::join(batch.lines.iter().map(|m| (m.params.get(1).map_or("", String::as_str), m.tag(multiline::CONCAT).is_some())));
        let tags = ["time", "msgid", "+draft/reply"][..if whole { 3 } else { 1 }]
            .iter()
            .copied()
            .filter_map(|k| batch.open.tag(k).or_else(|| first.tag(k)).filter(|v| !v.is_empty()).map(|v| (k.to_owned(), Some(v.to_owned()))))
            .collect();
        let target = batch.open.params.get(2).or(first.params.first()).cloned().unwrap_or_default();
        let source = batch.open.source.clone().or_else(|| first.source.clone());
        let msg = Message { tags, source, command: first.command.clone(), params: vec![target, text] };
        match batch.history {
            Some(h) if self.pages.contains_key(&h) => self.replay(&h, &msg, whole, now),
            _ => self.on_message(&msg, now, out),
        }
    }

    /// History can be asked for: the user wants it, and the server has
    /// batches, chathistory and server-time (without times there are no
    /// anchors to page from).
    fn history_on(&self) -> bool {
        self.cfg.chathistory && ["batch", "server-time", history::CAP].iter().all(|c| self.caps.is_enabled(c))
    }

    /// The history page (a chathistory page or ZNC's playback) batch `r`
    /// is part of: the nearest tracked one around it, else `r` itself when
    /// it is a page the tracker had no room for.
    fn page_of(&self, r: &str) -> Option<String> {
        self.within(r, history::BATCH, &self.pages).or_else(|| self.within(r, playback::BATCH, &self.pages))
    }

    /// The batch of type `kind` held in `held` that `r` is part of: the
    /// nearest tracked one around it, else `r` itself when the tracker had
    /// no room for it.
    fn within<V>(&self, r: &str, kind: &str, held: &HashMap<String, V>) -> Option<String> {
        self.batches.enclosing(r, kind).filter(|b| held.contains_key(b)).or_else(|| held.contains_key(r).then(|| r.to_owned()))
    }

    /// The label batch `r` (opened by `msg`) answers: from the tracker,
    /// else the batch line's own tag (when the tracker had no room).
    fn batch_label(&self, r: &str, msg: &Message) -> Option<String> {
        self.batches.label(r).or_else(|| msg.tag("label").filter(|l| !l.is_empty()).map(str::to_owned))
    }

    /// The in-flight request a page with `label` for `target` answers. With
    /// labels on, only a page with our label answers one; anything else
    /// (a bouncer's replay, someone else's label) is unsolicited.
    fn answers(&self, label: Option<&str>, target: &str) -> Option<String> {
        let key = match label {
            Some(l) => self.labels.get(l).cloned(),
            None if !self.caps.is_enabled("labeled-response") => Some(target.to_ascii_lowercase()),
            None => None,
        }?;
        self.inflight.contains_key(&key).then_some(key)
    }

    /// Ask for a page, unless one is out for `target` already. Labeled,
    /// when the server labels its answers, so each page finds its request.
    fn request(&mut self, target: &str, kind: Kind, out: &mut Vec<Output>) {
        let key = target.to_ascii_lowercase();
        // One out already: this one goes once that is done (`settled`),
        // as asked, and opens its gap only then.
        if self.inflight.contains_key(&key) {
            self.queued.entry(key).or_insert_with(|| (target.to_owned(), kind));
            return;
        }
        // Until the gap is filled, the newest held stays where it is. The
        // latest page is a gap too: a live line (our own JOIN) must not
        // pass for held history, or a drop before the page leaves a hole.
        if matches!(kind, Kind::After(_) | Kind::Latest) && !self.gaps.contains_key(&key) {
            self.gaps.insert(key.clone(), None);
            // Live lines from here are past the hole until it is filled.
            self.tail.remove(&key);
        }
        let request = Request { target: target.to_owned(), kind, limit: self.page() };
        // The request keeps its msgid (the gap's bookkeeping needs it); a
        // server that names messages only by time is asked by time.
        let timed = !self.isupport.takes_msgid();
        let mut msg = if timed { Request { kind: by_time(&request.kind), ..request.clone() }.message() } else { request.message() };
        if self.caps.is_enabled("labeled-response") {
            self.label_seq += 1;
            let label = format!("hl{}", self.label_seq);
            msg.tags.push(("label".into(), Some(label.clone())));
            self.labels.insert(label, key.clone());
        }
        self.inflight.insert(key, Inflight { request, retried: false, by_time: timed });
        out.push(Output::Send(msg));
    }

    /// What `target` missed: everything after the newest line held, else
    /// the latest page.
    fn backfill(&mut self, target: &str, out: &mut Vec<Output>) {
        if !self.history_on() {
            out.push(self.filled(target));
            return;
        }
        let kind = self.book.newest(target).map_or(Kind::Latest, |a| Kind::After(a.clone()));
        self.request(target, kind, out);
    }

    /// The page before the oldest line held. Without history the window
    /// is told at once that nothing older will come; after giving up, that
    /// nothing comes now. Before registration ends (the server's page
    /// limit, and every gap fill, come first), or with a request out, it
    /// waits. Once the server's history ended, the cache has been read
    /// already (`conn::older`): this is the start.
    fn older(&mut self, target: &str, out: &mut Vec<Output>) {
        if !self.history_on() {
            out.push(self.history_event(target, Vec::new(), true));
            return;
        }
        let key = target.to_ascii_lowercase();
        if !self.synced {
            self.queued_older.insert(key, target.to_owned());
            return;
        }
        if self.ended.contains(&key) {
            out.push(self.history_event(target, Vec::new(), true));
            return;
        }
        if self.gave_up.contains(&key) {
            out.push(self.history_event(target, Vec::new(), false));
            return;
        }
        if self.inflight.contains_key(&key) {
            self.queued_older.insert(key, target.to_owned());
            return;
        }
        let kind = self.book.oldest(target).map_or(Kind::Latest, |a| Kind::Before(a.clone()));
        self.request(target, kind, out);
    }

    /// A window for `target` is open: keep it in the book, and bring a
    /// query up to date now if registered (later, `sync` does).
    fn open(&mut self, target: &str, out: &mut Vec<Output>) {
        let query = !self.isupport.is_channel(target);
        self.book.open(target, query);
        if query && self.synced {
            self.sync_query(target, out);
        }
    }

    /// A query's history since we last had it, and where it was read up
    /// to (the server sends a channel's marker on JOIN; a query's is asked).
    /// Callers keep services queries the user did not open out of here.
    fn sync_query(&mut self, nick: &str, out: &mut Vec<Output>) {
        if self.caps.is_enabled(READ_MARKER) {
            out.push(send("MARKREAD", [nick]));
        }
        self.backfill(nick, out);
    }

    /// Registered, with ISUPPORT known: bring every open query up to date,
    /// then ask who wrote to us while we were away. Channels catch up as
    /// they are joined.
    /// Services queries are the user's to open: never backfilled on
    /// their own.
    fn sync(&mut self, now: DateTime<Utc>, out: &mut Vec<Output>) {
        for nick in self.book.queries().into_iter().filter(|n| !services::is_service(n)) {
            self.sync_query(&nick, out);
        }
        // Gaps opened at start that nothing is filling (history is off):
        // the lines that waited are held now.
        let idle: Vec<String> = self.gaps.keys().filter(|k| !self.inflight.contains_key(*k)).cloned().collect();
        for key in idle {
            let name = self.book.get(&key).map_or_else(|| key.clone(), |k| k.name.clone());
            self.close_gap(&key, &name);
        }
        self.discover(now, out);
        // `Older` asked before now: after the gap fills it waited for.
        let waiting: Vec<String> = self.queued_older.keys().filter(|k| !self.inflight.contains_key(*k)).cloned().collect();
        for key in waiting {
            if let Some(target) = self.queued_older.remove(&key) {
                self.older(&target, out);
            }
        }
        self.play_back(now, out);
    }

    /// `CHATHISTORY TARGETS` to a little past now (the server's clock may
    /// be ahead of ours), from the earlier of where discovery got to and
    /// the newest line held, else a week back. Where it got to only moves
    /// once an answer is in full, so a TARGETS cut off (while channels
    /// caught up past it) is asked again from the same point.
    fn discover(&mut self, now: DateTime<Utc>, out: &mut Vec<Output>) {
        if !self.history_on() {
            return;
        }
        let from = self.book.discovered().into_iter().chain(self.book.last_seen()).min().unwrap_or(now - TimeDelta::days(history::DISCOVERY_DAYS));
        // Asked from here, so found from here on: until an answer is in
        // full, the next connection asks from here too.
        if self.book.discovered().is_none() {
            self.book.set_discovered(from);
        }
        self.discovering = Some(now);
        self.targets_pages = 1;
        self.request(history::TARGETS, Kind::Targets { from, to: now + TimeDelta::hours(1) }, out);
    }

    /// The TARGETS answer: each name we may open is a query to open and
    /// bring up to date; its first page opens its window, at the end of
    /// the list. A full answer asks on from its last name's time (at most
    /// `MAX_TARGETS_PAGES` in all); a short one means all were found.
    fn finish_targets(&mut self, names: Vec<Found>, out: &mut Vec<Output>) {
        let Some(Inflight { request, .. }) = self.inflight.remove(history::TARGETS) else { return };
        self.labels.retain(|_, k| k != history::TARGETS);
        let full = names.len() >= request.limit;
        let last = names.last().and_then(|(_, at)| *at);
        for (name, _) in names {
            if self.auto_opens(&name) {
                self.book.open(&name, true);
                self.sync_query(&name, out);
            }
        }
        let Kind::Targets { from, to } = request.kind else { return };
        match last.filter(|at| full && *at > from) {
            Some(next) if self.targets_pages < history::MAX_TARGETS_PAGES => {
                self.targets_pages += 1;
                self.request(history::TARGETS, Kind::Targets { from: next, to }, out);
            }
            // Full but no further on, or out of requests: given up for
            // this connection, and the next asks from the same point.
            Some(_) => {}
            None if full => {}
            None => self.discovered_all(),
        }
    }

    /// Every TARGETS of this connection is answered in full.
    fn discovered_all(&mut self) {
        if let Some(at) = self.discovering {
            self.book.set_discovered(at);
        }
    }

    /// `PLAY` is how history comes: the user wants history, ZNC's playback
    /// cap is on, and the server has no chathistory (which wins).
    fn playback_on(&self) -> bool {
        self.cfg.chathistory && self.caps.is_enabled(playback::CAP) && !self.history_on()
    }

    /// A bouncer that replays what we missed unasked (IRCCloud's, given a
    /// client id), with no chathistory to ask instead.
    fn self_replays(&self) -> bool {
        self.cfg.self_replays && !self.history_on()
    }

    /// A bouncer's replay is history to keep: ZNC's, asked for with
    /// `PLAY`, or one that replays unasked.
    fn bouncer_replay(&self) -> bool {
        self.playback_on() || self.self_replays()
    }

    /// One `PLAY` asks for every buffer's lines (queries too) since the
    /// newest line held anywhere on this network, or for all of them when
    /// nothing is held. A bouncer that replays unasked gets no `PLAY`, but
    /// what it sends timed before now is its replay all the same.
    fn play_back(&mut self, now: DateTime<Utc>, out: &mut Vec<Output>) {
        if self.self_replays() {
            self.play = Some(now);
            return;
        }
        if !self.playback_on() {
            return;
        }
        let since = playback::since(self.book.last_seen());
        self.play = Some(DateTime::from_timestamp(since, 0).map_or(now, |t| t.max(now)));
        self.playing = Some(HashMap::new());
        out.push(Output::Send(playback::play(since)));
        out.push(send("PING", [playback::DONE]));
    }

    /// ZNC's `PONG` to the `PING` after our `PLAY`: the replay is in, and
    /// the newest lines that came meanwhile are held now.
    fn played(&mut self) {
        for (_, (name, query, newest)) in self.playing.take().unwrap_or_default() {
            self.book.reach(&name, query, None, Some(&newest));
        }
    }

    /// While our `PLAY` is unanswered: `lines` (with a msgid) widen what
    /// is held at the oldest end at once, and their newest waits for the
    /// PONG (`played`). False, with nothing done, when no `PLAY` is out.
    fn park(&mut self, name: &str, query: bool, lines: &[Line]) -> bool {
        let Some(playing) = &mut self.playing else { return false };
        let ided = || lines.iter().filter(|l| l.msgid.is_some());
        self.book.open(name, query);
        let (Some(first), Some(last)) = (ided().min_by_key(|l| l.time), ided().max_by_key(|l| l.time)) else { return true };
        let last = Anchor::of(last);
        let key = name.to_ascii_lowercase();
        if playing.get(&key).is_none_or(|(_, _, a)| last.time >= a.time) {
            playing.insert(key, (name.to_owned(), query, last));
        }
        self.book.reach(name, query, Some(&Anchor::of(first)), None);
        true
    }

    /// ZNC's echo of our own `PLAY` (with echo-message), however ZNC
    /// spells it back: by what it is, not its exact text.
    fn play_echo(&self, msg: &Message) -> bool {
        self.play.is_some()
            && matches!(msg.command.as_str(), "PRIVMSG" | "NOTICE")
            && msg.nick().is_some_and(|n| self.is_me(n))
            && msg.params.first().is_some_and(|t| t.eq_ignore_ascii_case(playback::MODULE))
            && msg.params.get(1).and_then(|t| t.get(..5)).is_some_and(|p| p.eq_ignore_ascii_case("PLAY "))
    }

    /// A services query the user hasn't opened. Our own lines there (an
    /// echo, or one sent from another client) open nothing: they can hold
    /// a password.
    fn unopened_service(&self, target: &Target) -> bool {
        matches!(target, Target::Query(n) if services::is_service(n) && !self.book.get(n).is_some_and(|k| k.query))
    }

    /// A message outside any history batch that is still ZNC's replay:
    /// without batches, one timed at or before our `PLAY`. With batches
    /// the whole replay is in them, so a loose line is news even when a
    /// clock ahead of the server's makes it look old. A bouncer that
    /// replays unasked never batches it, batch on or not.
    fn loose_replay(&self, msg: &Message) -> bool {
        matches!(msg.command.as_str(), "PRIVMSG" | "NOTICE")
            && msg.tag("batch").is_none()
            && (self.self_replays() || !self.caps.is_enabled("batch"))
            && self.play.is_some_and(|until| server_time(msg).is_some_and(|t| t <= until))
    }

    /// One loose replayed message: shown as its live copy would be, but as
    /// a page of one replayed line. Nothing else the live one does (peers)
    /// happens. A server-buffer line passes through as it is.
    fn replay_loose(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let mut shown = Vec::new();
        self.on_message(msg, now, &mut shown);
        for o in shown {
            match o {
                Output::Event(Event::Line { target: Target::Server, .. }) => out.push(o),
                Output::Event(Event::Line { target, line, .. }) => {
                    let name = target.name().unwrap_or_default().to_owned();
                    self.finish_playback(&name, vec![Line { replayed: true, ..line }], out);
                }
                _ => {}
            }
        }
    }

    /// ZNC's replay of one buffer (or one line of it, without batches):
    /// history, as one page. Empty (ZNC sends one per buffer on attach),
    /// it shows nothing. A services query's replay opens no window: only
    /// one the user has open shows it, and it is never cached.
    ///
    /// A replay we asked for (`playback_on`) is kept following the last
    /// line kept for its target on this connection, else as a break. The
    /// cache already holds the line a replay starts on when ZNC kept
    /// everything since we left (PLAY asks from that line's second). So
    /// only a replay that starts past what we hold leaves a break: ZNC's
    /// buffer ran out. Live lines then follow on from the replay.
    ///
    /// ZNC's plain replay (no playback module, or history off) is shown
    /// but never kept, and the tail is left alone: its lines' live copies
    /// were kept under the server's msgids, so under made-up ids they
    /// would be kept twice.
    fn finish_playback(&mut self, target: &str, mut lines: Vec<Line>, out: &mut Vec<Output>) {
        let query = !self.isupport.is_channel(target);
        let unasked_service = query && services::is_service(target) && !self.book.get(target).is_some_and(|k| k.query);
        if target.is_empty() || lines.is_empty() || unasked_service {
            return;
        }
        // Its newest waits for the end of the whole replay (`park`).
        if !self.park(target, query, &lines) {
            self.book.note(target, query, &lines);
        }
        // Held as far as the server goes, but not shown or kept.
        self.quiet_catch_up(&mut lines);
        if lines.is_empty() {
            return;
        }
        if self.bouncer_replay() {
            let key = target.to_ascii_lowercase();
            let below = match self.tail.get(&key) {
                Some(Tail::At(prev) | Tail::Behind(prev)) => Below::Joins(prev.clone()),
                Some(Tail::Hole) | None => Below::Breaks,
            };
            self.keep_run(target, &lines, below, Above::Leave, false);
            // After a hole, the replay is from before it: the next live
            // line still doesn't follow on, but more of the replay does.
            let dest = self.dest(target);
            if let Some(id) = lines.iter().rev().find(|l| cache::cacheable(&dest, l)).and_then(|l| l.msgid.clone()) {
                let behind = matches!(self.tail.get(&key), Some(Tail::Hole | Tail::Behind(_)));
                self.tail.insert(key, if behind { Tail::Behind(id) } else { Tail::At(id) });
            }
        }
        out.push(self.history_event(target, lines, false));
    }

    /// History that catches up on a gap (a page after what is held, the
    /// latest page, a bouncer's replay) without its joins, parts and quits,
    /// unless `reconnect_joins` asks for them: a reconnect's comings and
    /// goings are noise. Scrolling back still shows them.
    fn quiet_catch_up(&self, lines: &mut Vec<Line>) {
        if !self.cfg.reconnect_joins {
            lines.retain(|l| !matches!(l.kind, LineKind::Join | LineKind::Part | LineKind::Quit));
        }
    }

    /// A name from a TARGETS answer that we may open a query for: a nick
    /// (not a channel, not us), well formed, not a service (its history
    /// can hold passwords), and not held already (`sync` did those).
    fn auto_opens(&self, name: &str) -> bool {
        !name.is_empty()
            && !name.chars().any(|c| c.is_whitespace() || c.is_control())
            && !self.isupport.is_channel(name)
            && !self.is_me(name)
            && !services::is_service(name)
            && !self.book.get(name).is_some_and(|k| k.query)
    }

    /// One message of history page `h`: shown as its live copy would be,
    /// but only its line goes in the page, flagged `replayed`. Nothing
    /// else the live one does (peers, members, the topic) happens.
    /// Past the page's cap an item is only counted.
    fn replay(&mut self, h: &str, msg: &Message, whole: bool, now: DateTime<Utc>) {
        let Some(page) = self.pages.get_mut(h) else { return };
        // A message cut off by the drop is not one of the page's items:
        // the page reaches only as far as the last whole one.
        page.items += usize::from(whole);
        if page.items > page.cap {
            return;
        }
        let target = page.target.clone();
        let mut shown = Vec::new();
        let mut reacted = None;
        if matches!(msg.command.as_str(), "PRIVMSG" | "NOTICE") {
            self.on_message(msg, now, &mut shown);
        } else if msg.command == "TAGMSG" {
            reacted = self.reaction(msg, now);
        } else {
            self.replayed_event(&target, msg, now, &mut shown);
        }
        let anchor = Anchor::from_tags(msg).filter(|_| whole);
        let Some(page) = self.pages.get_mut(h) else { return };
        if let Some(a) = anchor {
            page.first.get_or_insert_with(|| a.clone());
            page.last = Some(a);
        }
        page.reactions.extend(reacted);
        page.lines.extend(shown.into_iter().filter_map(|o| match o {
            Output::Event(Event::Line { line, .. }) => Some(Line { replayed: true, ..line }),
            _ => None,
        }));
    }

    /// event-playback: a JOIN, PART, ... from history, as the line its
    /// live copy shows. Members, peers and the topic stay as they are now.
    fn replayed_event(&mut self, target: &str, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let nick = msg.nick().unwrap_or("").to_owned();
        let p = |i: usize| msg.params.get(i).map(String::as_str);
        let (kind, who, text, own) = match msg.command.as_str() {
            "JOIN" => (LineKind::Join, nick.clone(), join_text(&nick), self.is_me(&nick)),
            "PART" => (LineKind::Part, nick.clone(), part_text(&nick, p(1)), self.is_me(&nick)),
            "KICK" => {
                let victim = p(1).unwrap_or("").to_owned();
                let own = self.is_me(&victim);
                (LineKind::Kick, victim.clone(), kick_text(&victim, &nick, p(2)), own)
            }
            "QUIT" => (LineKind::Quit, nick.clone(), quit_text(&nick, p(0).unwrap_or("")), false),
            "NICK" => (LineKind::Nick, nick.clone(), nick_text(&nick, p(0).unwrap_or("")), self.is_me(&nick)),
            "TOPIC" => (LineKind::Topic, nick.clone(), topic_text(&nick, p(1).unwrap_or("")), self.is_me(&nick)),
            "MODE" => (LineKind::Mode, nick.clone(), mode_text(&nick, &msg.params.get(1..).unwrap_or_default().join(" ")), self.is_me(&nick)),
            _ => return,
        };
        let line = self.line(msg, now, kind, Some(&who), text, own);
        out.push(self.stamped(msg, self.dest(target), line));
    }

    /// A page is in (or `cut` off by the drop). It answers the request
    /// with our label (without labels, the one for its target); one nobody
    /// asked for is shown all the same. Empty, before the oldest, it is the
    /// start of history; full, after the newest, there is more to fetch;
    /// short, after the newest, the gap is closed.
    fn finish_page(&mut self, mut page: Page, cut: bool, out: &mut Vec<Output>) {
        if page.playback {
            return self.finish_playback(&page.target, page.lines, out);
        }
        // Items past the cap were dropped, next to the anchor or the live
        // end, so the page can't be said to join either. Cut off by the
        // drop, a page after still holds the part next to its anchor.
        let over = page.items > page.cap;
        let partial = cut || over;
        let answered = self.answers(page.label.as_deref(), &page.target).and_then(|k| self.inflight.remove(&k).map(|i| (k, i)));
        let Some((key, Inflight { request, by_time, .. })) = answered else {
            self.quiet_catch_up(&mut page.lines);
            self.widen_unsolicited(&page);
            self.keep_run(&page.target, &page.lines, Below::Breaks, Above::Breaks, false);
            if !page.lines.is_empty() {
                out.push(self.history_event(&page.target, page.lines, false));
            }
            return;
        };
        self.labels.retain(|_, k| *k != key);
        let full = page.items >= request.limit;
        // Asked from a millisecond past the anchor (`by_time`): the anchor,
        // and its millisecond on the held side of it, are held already.
        let shown = page.lines.len();
        if by_time
            && let Kind::After(from) | Kind::Before(from) = &request.kind
            && let Some(id) = from.server_msgid()
        {
            let at = page.lines.iter().position(|l| l.msgid.as_deref() == Some(id));
            match (&request.kind, at) {
                (Kind::After(_), Some(i)) => drop(page.lines.drain(..=i)),
                (Kind::Before(_), Some(i)) => page.lines.truncate(i),
                _ => {}
            }
            // Full of held lines only (the anchor past the page's far end,
            // or nothing past it): one millisecond holds more than a page,
            // and asking from it again would bring the same page. Asked
            // once more strictly by time, the rest of that millisecond is
            // given up on (no join is claimed across it), and paging moves on.
            if full && !cut && (at.is_none() || page.lines.is_empty()) {
                let strict = if matches!(request.kind, Kind::After(_)) { Kind::After(from.by_time()) } else { Kind::Before(from.by_time()) };
                self.request(&request.target, strict, out);
                return;
            }
        }
        let fresh = page.items.saturating_sub(shown - page.lines.len());
        if matches!(request.kind, Kind::After(_) | Kind::Latest) {
            self.quiet_catch_up(&mut page.lines);
        }
        // Only the end the request moves: a page before can tie in time
        // with the newest held, and must not pull it back. Cut off, a page
        // after still got the part next to what is held, and the latest
        // page (nothing held) its oldest run, which the next connection
        // asks on from; a page before got its far end only.
        let (first, last) = match (&request.kind, cut) {
            (Kind::After(_), _) => (None, page.last.as_ref()),
            (Kind::Latest, true) => (page.first.as_ref(), page.last.as_ref()),
            (_, true) => (None, None),
            (Kind::Before(_), false) => (page.first.as_ref(), None),
            (Kind::Latest | Kind::Targets { .. }, false) => (page.first.as_ref(), page.last.as_ref()),
        };
        if first.is_some() || last.is_some() {
            let query = !self.isupport.is_channel(&request.target);
            self.book.reach(&request.target, query, first, last);
        }
        // How it meets what the cache holds: as it meets what is held here.
        // From a made-up anchor the server was asked strictly by time, and
        // the rest of the anchor's millisecond may be skipped: no join.
        let joins = |a: &Anchor| a.server_msgid().map(str::to_owned);
        let (below, above) = match (&request.kind, partial) {
            (Kind::After(a), _) if !over => (joins(a).map_or(Below::Breaks, Below::Joins), Above::Breaks),
            (Kind::Before(a), false) => (Below::Breaks, joins(a).map_or(Above::Breaks, Above::Joins)),
            _ => (Below::Breaks, Above::Breaks),
        };
        let before = matches!(request.kind, Kind::Before(_));
        self.keep_run(&request.target, &page.lines, below, above, before);
        let newest_kept = {
            let dest = self.dest(&request.target);
            page.lines.iter().rev().find(|l| cache::cacheable(&dest, l)).and_then(|l| l.msgid.clone())
        };
        if cut {
            if !page.lines.is_empty() {
                out.push(self.page_event(&request.target, page.lines, false, before));
            }
            return;
        }
        let start = fresh == 0 && matches!(request.kind, Kind::Latest | Kind::Before(_));
        // Short before: the server's history ends here, the cache's may not.
        let ended = matches!(request.kind, Kind::Before(_)) && !full && self.keep.is_some();
        if ended {
            self.ended.insert(key.clone());
        }
        if start && ended {
            out.push(Output::CacheOlder(request.target.clone()));
        } else {
            out.push(self.page_event(&request.target, page.lines, start, before));
        }
        // The page reaches the live end: live lines follow on from it.
        if matches!(request.kind, Kind::Latest) {
            if !partial {
                self.tail_unless_known(&request.target, newest_kept.clone());
            }
            self.close_gap(&key, &request.target);
            out.push(self.filled(&request.target));
        }
        if let Kind::After(from) = &request.kind {
            match page.last.filter(|l| full && l != from) {
                Some(last) => self.request(&request.target, Kind::After(last), out),
                None if !full => {
                    if !partial {
                        self.tail_unless_known(&request.target, newest_kept.or_else(|| from.server_msgid().map(str::to_owned)));
                    }
                    self.close_gap(&key, &request.target);
                    out.push(self.filled(&request.target));
                }
                // Full but no further on: the gap stays open for next time,
                // and this connection has all it will get.
                None => out.push(self.filled(&request.target)),
            }
        }
        self.settled(&key, out);
    }

    /// A page nobody asked for widens what is held only where it touches
    /// it (or where nothing is held), never the newest while a request or
    /// a gap is open: anything else would bridge lines never fetched.
    fn widen_unsolicited(&mut self, page: &Page) {
        let (Some(first), Some(last)) = (&page.first, &page.last) else { return };
        let key = page.target.to_ascii_lowercase();
        let held = self.book.get(&page.target);
        let (newest, oldest) = (held.and_then(|k| k.newest.as_ref()), held.and_then(|k| k.oldest.as_ref()));
        let busy = self.inflight.contains_key(&key) || self.gaps.contains_key(&key);
        let to_newest = !busy && newest.is_none_or(|n| first.time <= n.time);
        let to_oldest = oldest.is_none_or(|o| last.time >= o.time);
        if to_newest || to_oldest {
            let query = !self.isupport.is_channel(&page.target);
            self.book.reach(&page.target, query, to_oldest.then_some(first), to_newest.then_some(last));
        }
    }

    /// The gap is filled: the live lines seen meanwhile are held now.
    fn close_gap(&mut self, key: &str, target: &str) {
        if let Some(Some(live)) = self.gaps.remove(key) {
            let query = !self.isupport.is_channel(target);
            self.book.reach(target, query, None, Some(&live));
        }
    }

    /// The request for `key` is done: send the request that met it, then
    /// an `Older` that waited for it (behind that one, if it went).
    fn settled(&mut self, key: &str, out: &mut Vec<Output>) {
        if self.inflight.contains_key(key) {
            return;
        }
        if let Some((target, kind)) = self.queued.remove(key) {
            self.request(&target, kind, out);
        }
        if let Some(target) = self.queued_older.remove(key) {
            self.older(&target, out);
        }
    }

    /// `target`'s history for this connection is in: its latest page or
    /// gap fill answered, given up on, or history can't come.
    fn filled(&self, target: &str) -> Output {
        Output::Event(Event::Filled { network: self.network.clone(), target: self.dest(target) })
    }

    /// A labeled request answered with a bare ACK: nothing there.
    fn on_ack(&mut self, msg: &Message, out: &mut Vec<Output>) {
        let Some(key) = msg.tag("label").and_then(|l| self.labels.remove(l)) else { return };
        let Some(Inflight { request, .. }) = self.inflight.remove(&key) else { return };
        // TARGETS with no names: nobody wrote, so all were found.
        if key == history::TARGETS {
            self.discovered_all();
            return;
        }
        let start = matches!(request.kind, Kind::Latest | Kind::Before(_));
        if matches!(request.kind, Kind::Before(_)) && self.keep.is_some() {
            self.ended.insert(key.clone());
            out.push(Output::CacheOlder(request.target.clone()));
        } else {
            out.push(self.history_event(&request.target, Vec::new(), start));
        }
        if let Kind::After(from) = &request.kind {
            self.tail_unless_known(&request.target, from.server_msgid().map(str::to_owned));
        }
        if matches!(request.kind, Kind::Latest | Kind::After(_)) {
            self.close_gap(&key, &request.target);
        }
        if matches!(request.kind, Kind::Latest | Kind::After(_)) {
            out.push(self.filled(&request.target));
        }
        self.settled(&key, out);
    }

    /// `FAIL CHATHISTORY <code> <subcommand> <target> :why`. A msgid the
    /// server can't find is asked for again by its time, once; after that
    /// the window stops waiting, and the server buffer says why.
    fn on_fail(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let by_label = msg.tag("label").and_then(|l| self.labels.remove(l));
        let key = by_label.or_else(|| msg.params.get(3).map(|t| t.to_ascii_lowercase()).filter(|k| self.inflight.contains_key(k)));
        let Some(key) = key else { return };
        let Some(Inflight { request, retried, by_time }) = self.inflight.remove(&key) else { return };
        self.labels.retain(|_, k| *k != key);
        // Already asked by time: nothing to retry.
        let again = match &request.kind {
            Kind::Before(_) | Kind::After(_) if retried || by_time => None,
            // A made-up anchor went out by time already.
            Kind::Before(a) if a.server_msgid().is_some() => Some(Kind::Before(a.by_time())),
            Kind::After(a) if a.server_msgid().is_some() => Some(Kind::After(a.by_time())),
            _ => None,
        };
        if let Some(kind) = again {
            self.request(&request.target, kind, out);
            if let Some(i) = self.inflight.get_mut(&key) {
                i.retried = true;
            }
            return;
        }
        let text = format!("Can't get history for {}: {}", request.target, last(msg));
        let line = self.line(msg, now, LineKind::Error, None, text, false);
        out.push(self.event_line(Target::Server, line));
        if key == history::TARGETS {
            return;
        }
        // A gap given up on stays open: the next connection asks again.
        if matches!(request.kind, Kind::Before(_)) {
            self.gave_up.insert(key.clone());
        }
        out.push(self.history_event(&request.target, Vec::new(), false));
        if matches!(request.kind, Kind::Latest | Kind::After(_)) {
            out.push(self.filled(&request.target));
        }
        self.settled(&key, out);
    }

    fn request_caps(&mut self, out: &mut Vec<Output>) {
        let reqs = self.caps.to_request();
        if reqs.is_empty() {
            return self.after_caps(out);
        }
        self.reg = Reg::CapReq(reqs.len());
        for req in reqs {
            out.push(send("CAP", ["REQ".to_owned(), req]));
        }
    }

    fn got_reply(&mut self, out: &mut Vec<Output>) {
        if let Reg::CapReq(n) = self.reg {
            if n <= 1 {
                self.after_caps(out);
            } else {
                self.reg = Reg::CapReq(n - 1);
            }
        }
    }

    /// Whether the server's `sasl` cap offers `mech` (no list offers any).
    fn offers(&self, mech: &str) -> bool {
        self.caps.is_enabled("sasl") && self.caps.value("sasl").is_none_or(|v| v.split(',').any(|m| m.eq_ignore_ascii_case(mech)))
    }

    /// Caps are settled. SASL must finish before CAP END, or the server
    /// registers us unauthenticated. A presented certificate is tried
    /// first; without one offered, the password as before.
    fn after_caps(&mut self, out: &mut Vec<Output>) {
        if self.cfg.cert.is_some() && self.offers("EXTERNAL") {
            self.reg = Reg::Sasl(Mech::External);
            out.push(send("AUTHENTICATE", ["EXTERNAL"]));
        } else {
            self.plain(out);
        }
    }

    fn plain(&mut self, out: &mut Vec<Output>) {
        if self.cfg.sasl.is_none() {
            return self.end_cap(out);
        }
        if self.offers("PLAIN") {
            self.reg = Reg::Sasl(Mech::Plain);
            out.push(send("AUTHENTICATE", ["PLAIN"]));
        } else {
            out.push(Output::Stop("the server does not offer SASL PLAIN".into()));
        }
    }

    fn on_authenticate(&mut self, msg: &Message, out: &mut Vec<Output>) {
        if msg.params.first().map(String::as_str) != Some("+") {
            return;
        }
        match self.reg {
            // The certificate says who we are: nothing to add.
            Reg::Sasl(Mech::External) => out.push(send("AUTHENTICATE", ["+"])),
            Reg::Sasl(Mech::Plain) => {
                let Some(creds) = &self.cfg.sasl else { return };
                for chunk in sasl::chunks(&sasl::plain("", &creds.username, &creds.password)) {
                    out.push(send("AUTHENTICATE", [chunk]));
                }
            }
            _ => {}
        }
    }

    /// 904 to EXTERNAL: the certificate isn't on any account. The password
    /// if there is one, else stop: never on unauthenticated by surprise.
    fn cert_refused(&mut self, _msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let path = self.cfg.cert.as_ref().map(|c| c.path.display().to_string()).unwrap_or_default();
        if self.cfg.sasl.is_none() {
            return out.push(Output::Stop(format!("the server refused the certificate in {path}")));
        }
        self.refused = true;
        let line = self.local(LineKind::Server, format!("The server refused the certificate ({path}); logging in with your password."), now);
        out.push(self.event_line(Target::Server, line));
        self.plain(out);
    }

    fn end_cap(&mut self, out: &mut Vec<Output>) {
        if matches!(self.reg, Reg::CapLs | Reg::CapReq(_) | Reg::Sasl(_)) {
            self.reg = Reg::Registering;
            out.push(send("CAP", ["END"]));
        }
    }

    fn on_welcome(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        // A server that ignores CAP registers us without SASL; don't go on
        // unauthenticated when the user asked for authentication.
        if self.cfg.sasl.is_some() && !self.authed {
            out.push(Output::Stop("server registered us before SASL finished".into()));
            return;
        }
        self.reg = Reg::Done;
        if let Some(n) = msg.params.first() {
            self.nick = n.clone();
        }
        out.push(Output::Event(Event::Status { network: self.network.clone(), status: ConnStatus::Connected { nick: self.nick.clone() } }));
        let line = self.line(msg, now, LineKind::Server, None, last(msg).to_owned(), false);
        out.push(self.event_line(Target::Server, line));
        for ch in &self.cfg.channels {
            let params: Vec<&str> = ch.splitn(2, ' ').collect();
            out.push(send("JOIN", params));
        }
    }

    /// A store line for `msg`: server time and msgid from its tags.
    fn line(&mut self, msg: &Message, now: DateTime<Utc>, kind: LineKind, nick: Option<&str>, text: String, own: bool) -> Line {
        self.seq += 1;
        let time = msg.tag("time").and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map_or(now, |t| t.with_timezone(&Utc));
        let msgid = msg.tag("msgid").filter(|m| !m.is_empty()).map(str::to_owned);
        let (text, raw) = crate::store::uncoded(text);
        Line {
            raw,
            seq: self.seq,
            time,
            msgid,
            kind,
            nick: nick.map(str::to_owned),
            text,
            own,
            delivery: Delivery::Sent,
            boundary: false,
            replayed: false,
            via: None,
            reply_to: msg.tag("+draft/reply").filter(|m| !m.is_empty()).map(str::to_owned),
        }
    }

    fn peer(&self, nick: &str, change: PeerChange) -> Output {
        Output::Event(Event::Peer { network: self.network.clone(), nick: nick.to_owned(), change })
    }

    /// `msg`'s sender as seen: their `user@host` when the source has one.
    fn seen(&self, msg: &Message, nick: &str) -> Output {
        let host = msg.source.as_deref().and_then(|s| s.split_once('!')).map(|(_, h)| h.to_owned()).filter(|h| !h.is_empty());
        self.peer(nick, PeerChange::Seen { host })
    }

    fn event_line(&self, target: Target, line: Line) -> Output {
        Output::Event(Event::Line { network: self.network.clone(), target, line })
    }

    /// `line`, said by `msg` in `target`, as an event, with a msgid made up
    /// from what it says (`msgid::made_up`) when that is the only way its
    /// live and replayed copies get one key, so they are one line and it
    /// can be cached:
    /// - on a replaying bouncer (ZNC's playback, IRCCloud's), always, the
    ///   server's msgid replaced: ZNC passes it on live lines but replays
    ///   without it (ruling Q1);
    /// - else without chathistory, on a line the server gave none.
    ///
    /// Never in the server buffer, and never without server-time: our
    /// clock differs between copies.
    fn stamped(&mut self, msg: &Message, target: Target, mut line: Line) -> Output {
        let wanted = self.bouncer_replay() || (line.msgid.is_none() && !self.history_on());
        if wanted && !matches!(target, Target::Server) && server_time(msg).is_some() {
            line.msgid = Some(crate::msgid::made_up_nth(&target, &line, self.nth_alike(msg, &target, &line)));
        }
        self.event_line(target, line)
    }

    /// How many lines saying what `line` says, at its millisecond, came
    /// before it in its stream: live, the loose replay, or one batch. A
    /// replay numbers its copies as the live run did, so each meets its own.
    fn nth_alike(&mut self, msg: &Message, target: &Target, line: &Line) -> u32 {
        let stream = match msg.tag("batch") {
            Some(b) => format!("batch {b}"),
            None if self.loose_replay(msg) => "replay".to_owned(),
            None => "live".to_owned(),
        };
        let name = target.name().unwrap_or_default().to_ascii_lowercase();
        let run = self.alike.entry((stream, name)).or_default();
        if run.0 != Some(line.time) {
            *run = (Some(line.time), HashMap::new());
        }
        let n = run.1.entry(crate::msgid::made_up(target, line)).or_insert(0);
        *n += 1;
        *n - 1
    }

    fn is_me(&self, nick: &str) -> bool {
        nick.eq_ignore_ascii_case(&self.nick)
    }

    /// A channel or a nick, as a buffer target.
    fn dest(&self, name: &str) -> Target {
        if self.isupport.is_channel(name) { Target::Channel(name.to_owned()) } else { Target::Query(name.to_owned()) }
    }

    fn history_event(&self, target: &str, lines: Vec<Line>, start: bool) -> Output {
        self.page_event(target, lines, start, false)
    }

    /// A page from before every line shown (`Event::History::older`).
    /// Lines already shown live are left out (`unseen`).
    fn page_event(&self, target: &str, lines: Vec<Line>, start: bool, older: bool) -> Output {
        let sent = lines.len();
        let lines = self.unseen(target, lines);
        Output::Event(Event::History { network: self.network.clone(), target: self.dest(target), lines, start, older, sent })
    }

    /// `lines` of history for `target`, less those already shown live by
    /// msgid. A page asked for before a line came live (our JOIN's, or a
    /// gap's), or asked again after a drop cut it off, can hold that line:
    /// the server stored it before it read the request. ZNC's replay to a
    /// `PLAY` it reads late does the same, under the same made-up msgid.
    /// What is held and cached still moves by the whole page.
    fn unseen(&self, target: &str, mut lines: Vec<Line>) -> Vec<Line> {
        lines.retain(|l| !l.msgid.as_deref().is_some_and(|id| self.book.was_live(target, id)));
        lines
    }

    /// Every live line shown widens the book, so the next request starts
    /// past what is held; while its target's gap is filling, it waits for
    /// the gap to close. History moves the book in `finish_page`, which
    /// knows which end a page is next to.
    fn note(&mut self, out: &[Output]) {
        for o in out {
            let Output::Event(Event::Line { target, line, .. }) = o else { continue };
            let Some(name) = target.name() else { continue };
            if line.own && self.unopened_service(target) {
                continue;
            }
            let query = matches!(target, Target::Query(_));
            match self.gaps.get_mut(&name.to_ascii_lowercase()) {
                Some(pending) => {
                    self.book.open(name, query);
                    if line.msgid.is_some() && pending.as_ref().is_none_or(|p| line.time >= p.time) {
                        *pending = Some(Anchor::of(line));
                    }
                }
                None => {
                    // Held back while our PLAY is unanswered. Cut off, the
                    // next PLAY brings this line again, and its copy is
                    // left out by msgid (`unseen`): that covers the newest
                    // `LIVE_KEPT` (500) live lines per target, ZNC's
                    // default `MaxBufferSize`.
                    let line = std::slice::from_ref(line);
                    if !self.park(name, query, line) {
                        self.book.note(name, query, line);
                    }
                }
            }
            if let Some(id) = &line.msgid {
                self.book.shown_live(name, query, id);
            }
            self.keep_live(target, line);
        }
    }

    fn on_message(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let Some(to) = msg.params.first() else { return };
        let mut text = msg.params.get(1).map_or("", String::as_str);
        let from_user = msg.source.as_deref().is_some_and(|s| s.contains('!'));
        let from = msg.nick().unwrap_or("");
        let own = from_user && self.is_me(from);
        let mut kind = if msg.command == "NOTICE" { LineKind::Notice } else { LineKind::Privmsg };
        if let Some(ctcp) = text.strip_prefix('\x01') {
            let ctcp = ctcp.strip_suffix('\x01').unwrap_or(ctcp);
            match ctcp.strip_prefix("ACTION") {
                Some(rest) if msg.command == "PRIVMSG" => {
                    kind = LineKind::Action;
                    text = rest.strip_prefix(' ').unwrap_or(rest);
                }
                // Other CTCP (VERSION, PING, ...) isn't shown.
                _ => return,
            }
        }
        let relay = from_user && !own && kind == LineKind::Privmsg && bridge::is_bridge(&self.cfg.bridges, from);
        // A bridge's multiline message whose lines aren't all one person's:
        // each line stands alone, unwrapped (or not) by itself. Their msgids
        // stay distinct, and line `i` is timed `i` ms after the message,
        // so two that say the same (a pasted `}`) aren't one line by what
        // they say (`Buffer::insert`) or by a made-up id.
        if relay && text.contains('\n') && bridge::unwrap_lines(text).is_none() {
            let msgid = msg.tag("msgid").filter(|m| !m.is_empty()).map(str::to_owned);
            let at = server_time(msg).unwrap_or(now);
            for (i, line) in text.split('\n').filter(|l| !l.is_empty()).enumerate() {
                let mut one = Message { params: vec![to.clone(), line.to_owned()], ..msg.clone() };
                if let Some(id) = msgid.as_deref().filter(|_| i > 0) {
                    one.tags.retain(|(k, _)| k != "msgid");
                    one.tags.push(("msgid".into(), Some(format!("{id}:{i}"))));
                }
                let time = at + chrono::Duration::milliseconds(i as i64);
                one.tags.retain(|(k, _)| k != "time");
                one.tags.push(("time".into(), Some(time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))));
                self.on_message(&one, now, out);
            }
            return;
        }
        let target = if !from_user {
            Target::Server
        } else if self.isupport.is_channel(to) {
            Target::Channel(to.clone())
        } else if own {
            Target::Query(to.clone())
        } else {
            Target::Query(from.to_owned())
        };
        if own && self.unopened_service(&target) {
            return;
        }
        if from_user && !own {
            out.push(self.seen(msg, from));
        }
        let mut nick = from_user.then(|| from.to_owned());
        let mut text = text.to_owned();
        // A relay bot's `<name> text` reads as `name`'s own line; the bot's
        // own words and actions stay its.
        let mut via = None;
        if relay && let Some((relayed, name, rest)) = bridge::unwrap_lines(&text) {
            (kind, nick, text, via) = (relayed, Some(name), rest, Some(from.to_owned()));
        }
        let line = Line { via, ..self.line(msg, now, kind, nick.as_deref(), text, own) };
        out.push(self.stamped(msg, target, line));
    }

    /// Adds `nick` to a channel we are in, noting the change if there is one.
    fn add_member(&mut self, chan: &str, nick: &str) {
        let key = chan.to_ascii_lowercase();
        let Some((spelled, m)) = self.members.get_mut(&key) else { return };
        if m.insert(nick.to_ascii_lowercase(), nick.to_owned()).as_deref() != Some(nick) {
            self.members_changed.insert(key, spelled.clone());
        }
    }

    /// Drops `nick` from a channel we are in, noting the change if there is one.
    fn drop_member(&mut self, chan: &str, nick: &str) {
        let key = chan.to_ascii_lowercase();
        let Some((spelled, m)) = self.members.get_mut(&key) else { return };
        if m.remove(&nick.to_ascii_lowercase()).is_some() {
            self.members_changed.insert(key, spelled.clone());
        }
    }

    fn on_join(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let (Some(nick), Some(chan)) = (msg.nick().map(str::to_owned), msg.params.first().cloned()) else { return };
        let rejoined = self.is_me(&nick) && self.rejoining.remove(&chan.to_ascii_lowercase());
        if self.is_me(&nick) {
            self.members.insert(chan.to_ascii_lowercase(), (chan.clone(), HashMap::new()));
            out.push(Output::Event(Event::Joined { network: self.network.clone(), channel: chan.clone() }));
        } else {
            out.push(self.seen(msg, &nick));
        }
        self.add_member(&chan, &nick);
        let me = self.is_me(&nick);
        if !rejoined || self.cfg.reconnect_joins {
            let line = self.line(msg, now, LineKind::Join, Some(&nick), join_text(&nick), me);
            out.push(self.stamped(msg, Target::Channel(chan.clone()), line));
        }
        if me {
            if !self.history_on() && self.keep.is_some() && self.book.oldest(&chan).is_none() {
                out.push(Output::CacheLatest(chan.clone()));
            }
            self.book.open(&chan, false);
            self.backfill(&chan, out);
        }
    }

    fn left(&mut self, chan: &str, nick: &str, out: &mut Vec<Output>) {
        if self.is_me(nick) {
            self.rejoining.remove(&chan.to_ascii_lowercase());
            self.members.remove(&chan.to_ascii_lowercase());
            self.members_changed.insert(chan.to_ascii_lowercase(), chan.to_owned());
            out.push(Output::Event(Event::Parted { network: self.network.clone(), channel: chan.to_owned() }));
        } else {
            self.drop_member(chan, nick);
        }
    }

    fn on_part(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let (Some(nick), Some(chan)) = (msg.nick().map(str::to_owned), msg.params.first().cloned()) else { return };
        let text = part_text(&nick, msg.params.get(1).map(String::as_str));
        let line = self.line(msg, now, LineKind::Part, Some(&nick), text, self.is_me(&nick));
        out.push(self.stamped(msg, Target::Channel(chan.clone()), line));
        self.left(&chan, &nick, out);
    }

    fn on_kick(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let [chan, victim, rest @ ..] = msg.params.as_slice() else { return };
        let (chan, victim) = (chan.clone(), victim.clone());
        let by = msg.nick().unwrap_or("").to_owned();
        let text = kick_text(&victim, &by, rest.first().map(String::as_str));
        // Worded from the one who leaves, as a part or a quit is, so the
        // `<--` always points at the first nick.
        let line = self.line(msg, now, LineKind::Kick, Some(&victim), text, self.is_me(&victim));
        out.push(self.stamped(msg, Target::Channel(chan.clone()), line));
        self.left(&chan, &victim, out);
    }

    /// Channels `nick` is in, spelled as the server first gave them.
    fn channels_with(&self, nick: &str) -> Vec<String> {
        let key = nick.to_ascii_lowercase();
        let mut chans: Vec<String> = self.members.values().filter(|(_, m)| m.contains_key(&key)).map(|(c, _)| c.clone()).collect();
        chans.sort();
        chans
    }

    fn on_quit(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let Some(nick) = msg.nick().map(str::to_owned) else { return };
        let reason = msg.params.first().cloned().unwrap_or_default();
        let text = quit_text(&nick, &reason);
        if !self.is_me(&nick) {
            out.push(self.peer(&nick, PeerChange::Quit(reason)));
        }
        for chan in self.channels_with(&nick) {
            self.drop_member(&chan, &nick);
            let line = self.line(msg, now, LineKind::Quit, Some(&nick), text.clone(), false);
            out.push(self.stamped(msg, Target::Channel(chan), line));
        }
    }

    fn on_nick(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let (Some(old), Some(new)) = (msg.nick().map(str::to_owned), msg.params.first().cloned()) else { return };
        let own = self.is_me(&old);
        if own {
            self.nick = new.clone();
            out.push(Output::Event(Event::OwnNick { network: self.network.clone(), nick: new.clone() }));
        } else {
            out.push(self.peer(&old, PeerChange::Renamed(new.clone())));
        }
        for chan in self.channels_with(&old) {
            self.drop_member(&chan, &old);
            self.add_member(&chan, &new);
            let line = self.line(msg, now, LineKind::Nick, Some(&old), nick_text(&old, &new), own);
            out.push(self.stamped(msg, Target::Channel(chan), line));
        }
    }

    fn on_topic(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let [chan, topic, ..] = msg.params.as_slice() else { return };
        let (chan, topic) = (chan.clone(), topic.clone());
        let by = msg.nick().unwrap_or("").to_owned();
        out.push(Output::Event(Event::Topic { network: self.network.clone(), channel: chan.clone(), topic: Some(topic.clone()).filter(|t| !t.is_empty()) }));
        let line = self.line(msg, now, LineKind::Topic, Some(&by), topic_text(&by, &topic), self.is_me(&by));
        out.push(self.stamped(msg, Target::Channel(chan), line));
    }

    fn on_names(&mut self, msg: &Message, out: &mut Vec<Output>) {
        let [_, _, chan, names, ..] = msg.params.as_slice() else { return };
        let nicks: Vec<String> = names.split_whitespace().map(|n| self.isupport.bare_nick(n).to_owned()).collect();
        for nick in nicks.iter().filter(|n| !self.is_me(n)) {
            out.push(self.peer(nick, PeerChange::Seen { host: None }));
        }
        let chan = chan.clone();
        // Only for a channel we are in, and not through `add_member`: the
        // list is only sent at its end (366).
        if let Some((_, m)) = self.members.get_mut(&chan.to_ascii_lowercase()) {
            m.extend(nicks.iter().map(|n| (n.to_ascii_lowercase(), n.clone())));
        }
    }

    fn on_mode(&mut self, msg: &Message, now: DateTime<Utc>, out: &mut Vec<Output>) {
        let Some(target) = msg.params.first().cloned() else { return };
        let by = msg.nick().unwrap_or("").to_owned();
        let modes = msg.params[1..].join(" ");
        let (dest, own) = if self.isupport.is_channel(&target) { (Target::Channel(target), self.is_me(&by)) } else { (Target::Server, true) };
        let line = self.line(msg, now, LineKind::Mode, Some(&by), mode_text(&by, &modes), own);
        out.push(self.stamped(msg, dest, line));
    }

    pub fn command(&mut self, cmd: Command, now: DateTime<Utc>) -> Vec<Output> {
        // A raw line is the user's own: whatever it says goes.
        let raw = matches!(cmd, Command::Raw { .. });
        let out = self.run(cmd, now);
        // Our own lines, too: one without a msgid is a hole in the cache.
        self.note(&out);
        // Never with `out` in the message: it can hold AUTHENTICATE.
        debug_assert!(raw || safe_to_send(&out), "a made-up msgid was about to go to the server");
        out
    }

    fn run(&mut self, cmd: Command, now: DateTime<Utc>) -> Vec<Output> {
        match cmd {
            Command::Say { target, text, .. } => self.say(&target, &text, false, None, now),
            Command::Action { target, text, .. } => self.say(&target, &text, true, None, now),
            Command::Join { channel, key, .. } => vec![send("JOIN", std::iter::once(channel).chain(key))],
            Command::Part { channel, reason, .. } => vec![send("PART", std::iter::once(channel).chain(reason))],
            Command::Nick { nick, .. } => vec![send("NICK", [nick])],
            Command::Raw { line, .. } => match Message::parse(&line) {
                Ok(m) => vec![Output::Send(m)],
                Err(e) => {
                    let line = self.local(LineKind::Error, format!("Can't send {line:?}: {e}"), now);
                    vec![self.event_line(Target::Server, line)]
                }
            },
            Command::Whois { nick, window, .. } => {
                let shown = window.map_or(Target::Server, |w| self.dest(&w));
                self.whois.insert(nick.to_ascii_lowercase(), shown);
                vec![send("WHOIS", [nick])]
            }
            // conn handles it (file work) before it reaches the session.
            Command::Cert { .. } => Vec::new(),
            Command::Disconnect { reason, .. } => {
                vec![send("QUIT", reason.into_iter().collect::<Vec<_>>()), Output::Quit]
            }
            Command::Older { target, .. } => {
                let mut out = Vec::new();
                self.older(&target, &mut out);
                out
            }
            Command::Open { target, .. } => {
                let mut out = Vec::new();
                self.open(&target, &mut out);
                out
            }
            Command::React { target, parent, emoji, add, .. } => self.react(&target, &parent, &emoji, add, now),
            Command::Reply { target, parent, text, .. } => match self.no_tags(&parent) {
                Some(why) => vec![self.refused(&target, why, now)],
                None => self.say(&target, &text, false, Some(&parent), now),
            },
            Command::MarkRead { target, time, .. } => {
                if self.caps.is_enabled(READ_MARKER) {
                    vec![send("MARKREAD", [target, history::timestamp(time)])]
                } else {
                    Vec::new()
                }
            }
            Command::Reconnect { .. } => Vec::new(),
        }
    }

    /// `/cert`'s lines in `window`, and `NickServ CERT ADD` when logged in
    /// to an account the certificate isn't logging in to yet.
    pub fn cert_report(&mut self, window: Option<&str>, outcome: CertOutcome, now: DateTime<Utc>) -> Vec<Output> {
        const CONFIGURED: &str = "Set in config.toml (sasl.external); /cert makes nothing.";
        let mut said: Vec<(LineKind, String)> = Vec::new();
        let mut say = |s: String| said.push((LineKind::Server, s));
        let mut add = None;
        let logged_in = self.account.is_some();
        match &outcome {
            CertOutcome::Made { path, fingerprint } => {
                say(format!("Made a certificate for {}: {}", self.network, path.display()));
                say(format!("Fingerprint: {fingerprint}"));
                say(format!("For ircd.yaml (an oper block): certfp: \"{fingerprint}\""));
                if logged_in {
                    add = Some(fingerprint.clone());
                } else {
                    say("Log in, then /cert again to add it to your account.".into());
                }
                say("/reconnect to log in with it.".into());
            }
            CertOutcome::Have { path, fingerprint } | CertOutcome::Configured { path, fingerprint } => {
                say(format!("Certificate: {}", path.display()));
                say(format!("Fingerprint: {fingerprint}"));
                say(format!("For ircd.yaml (an oper block): certfp: \"{fingerprint}\""));
                let presented = self.cfg.cert.as_ref().is_some_and(|c| &c.fingerprint == fingerprint);
                say(match (presented, self.login) {
                    (true, Login::External) => "In use: logged in with it.",
                    (true, Login::PlainAfterRefusal) => "In use, but the server refused it; logged in with your password.",
                    (true, _) => "Presented, not used to log in.",
                    (false, _) => "Not in use yet: /reconnect to use it.",
                }
                .into());
                if logged_in && !(presented && self.login == Login::External) {
                    add = Some(fingerprint.clone());
                }
                if matches!(outcome, CertOutcome::Configured { .. }) {
                    say(CONFIGURED.into());
                }
            }
            CertOutcome::ConfirmFirst => {
                say("Replacing the certificate stops the old fingerprint working for NickServ and your oper block. /cert new confirm to replace it.".into())
            }
            CertOutcome::ConfiguredNoNew => say(CONFIGURED.into()),
            CertOutcome::NoPlace => say("Certificates aren't available here.".into()),
            CertOutcome::Failed(why) => said.push((LineKind::Error, format!("Certificate: {why}"))),
        }
        let shown = window.map_or(Target::Server, |w| self.dest(w));
        let mut out: Vec<Output> = said
            .into_iter()
            .map(|(kind, text)| {
                let line = self.local(kind, text, now);
                self.event_line(shown.clone(), line)
            })
            .collect();
        if let Some(fp) = add {
            out.push(send("PRIVMSG", ["NickServ".to_owned(), format!("CERT ADD {fp}")]));
        }
        out
    }

    fn local(&mut self, kind: LineKind, text: String, now: DateTime<Utc>) -> Line {
        self.seq += 1;
        let (text, raw) = crate::store::uncoded(text);
        Line {
            raw,
            seq: self.seq,
            time: now,
            msgid: None,
            kind,
            nick: None,
            text,
            own: true,
            delivery: Delivery::Sent,
            boundary: false,
            replayed: false,
            via: None,
            reply_to: None,
        }
    }

    /// PRIVMSG, split to fit. Each piece shows at once as our own line.
    /// With echo-message it is pending until the server's echo, the copy
    /// that stays (right time, msgid, order), takes its place (the store
    /// matches them); without it, ours is the copy and it is sent.
    fn say(&mut self, target: &str, text: &str, action: bool, reply: Option<&str>, now: DateTime<Utc>) -> Vec<Output> {
        let mut reply = reply.map(str::to_owned);
        let echo = self.caps.is_enabled("echo-message");
        let wrap = if action { "\x01ACTION \x01".len() } else { 0 };
        let budget = split::body_budget("PRIVMSG", target, self.nick.len() + 75).saturating_sub(wrap).max(1);
        let dest = if self.isupport.is_channel(target) { Target::Channel(target.to_owned()) } else { Target::Query(target.to_owned()) };
        // Writing to a services query is the user opening it: its echo
        // (and later lines of ours there) show in it.
        if self.unopened_service(&dest) {
            self.book.open(target, true);
        }
        let mut out = Vec::new();
        // Several lines, and the server takes them as one message: a batch
        // (or several, to stay inside its limits), each shown as one line
        // of ours that its echo replaces, as below.
        if !action
            && multiline::lines(text).len() > 1
            && let Some(limits) = self.multiline()
        {
            for batch in multiline::batches(text, budget, &limits) {
                self.batch_seq += 1;
                let r = format!("hirc{}", self.batch_seq);
                let joined = multiline::join(batch.iter().map(|p| (p.text, p.concat)));
                let mut l = self.local(LineKind::Privmsg, joined, now);
                l.nick = Some(self.nick.clone());
                if echo {
                    l.delivery = Delivery::Pending;
                }
                let mut open = Message::new("BATCH", [format!("+{r}"), multiline::CAP.to_owned(), target.to_owned()]);
                if let Some(p) = reply.take() {
                    l.reply_to = Some(p.clone());
                    open.tags.push(("+draft/reply".into(), Some(p)));
                }
                out.push(self.event_line(dest.clone(), l));
                out.push(Output::Send(open));
                for p in &batch {
                    let mut m = Message::new("PRIVMSG", [target, p.text]);
                    m.tags.push(("batch".into(), Some(r.clone())));
                    if p.concat {
                        m.tags.push((multiline::CONCAT.into(), None));
                    }
                    out.push(Output::Send(m));
                }
                out.push(send("BATCH", [format!("-{r}")]));
            }
            return out;
        }
        for line in text.lines().filter(|l| !l.is_empty()) {
            for chunk in split::split_utf8(line, budget) {
                let body = if action { format!("\x01ACTION {chunk}\x01") } else { chunk.to_owned() };
                let mut l = self.local(if action { LineKind::Action } else { LineKind::Privmsg }, chunk.to_owned(), now);
                l.nick = Some(self.nick.clone());
                if echo {
                    l.delivery = Delivery::Pending;
                }
                let tag = reply.take();
                l.reply_to = tag.clone();
                // Shown before it goes, so an echo can never beat it.
                out.push(self.event_line(dest.clone(), l));
                let mut m = Message::new("PRIVMSG", [target.to_owned(), body]);
                if let Some(p) = tag {
                    m.tags.push(("+draft/reply".into(), Some(p)));
                }
                out.push(Output::Send(m));
            }
        }
        out
    }

    /// Why nothing can be reacted or replied to here: the server takes no
    /// client tags, or the line's msgid is one hirc made up (never sent).
    fn no_tags(&self, parent: &str) -> Option<&'static str> {
        if !self.caps.is_enabled("message-tags") {
            Some("This server takes no reactions or replies (no message-tags)")
        } else if crate::msgid::is_made_up(parent) {
            Some("That line has no id from the server, so it can't be reacted or replied to")
        } else {
            None
        }
    }

    fn refused(&mut self, target: &str, why: &str, now: DateTime<Utc>) -> Output {
        let line = self.local(LineKind::Error, why.to_owned(), now);
        self.event_line(self.dest(target), line)
    }

    /// A reaction, as a TAGMSG. With echo-message the echo shows it, as
    /// for lines; without, it shows now.
    fn react(&mut self, target: &str, parent: &str, emoji: &str, add: bool, now: DateTime<Utc>) -> Vec<Output> {
        if let Some(why) = self.no_tags(parent) {
            return vec![self.refused(target, why, now)];
        }
        let tag = if add { "+draft/react" } else { "+draft/unreact" };
        let mut m = Message::new("TAGMSG", [target]);
        m.tags = vec![(tag.into(), Some(emoji.to_owned())), ("+draft/reply".into(), Some(parent.to_owned()))];
        let mut out = vec![Output::Send(m)];
        if !self.caps.is_enabled("echo-message") {
            let (parent, emoji, nick) = (parent.to_owned(), emoji.to_owned(), self.nick.clone());
            out.push(Output::Event(Event::Reaction { network: self.network.clone(), target: self.dest(target), parent, emoji, nick, add, time: now }));
        }
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::history::{Book, timestamp};

    pub(crate) fn now() -> DateTime<Utc> {
        "2026-10-22T12:00:00Z".parse().unwrap()
    }

    pub(crate) fn cfg() -> SessionConfig {
        SessionConfig {
            nickname: "alice".into(),
            alt_nicks: vec!["alice2".into()],
            username: "alice".into(),
            realname: "Alice".into(),
            password: None,
            sasl: None,
            channels: vec!["#test".into()],
            bridges: vec![],
            chathistory: true,
            history_page: None,
            self_replays: false,
            cert: None,
            reconnect_joins: false,
        }
    }

    pub(crate) fn feed(s: &mut Session, line: &str) -> Vec<Output> {
        s.handle(Message::parse(line).unwrap(), now())
    }

    pub(crate) fn sent(out: &[Output]) -> Vec<String> {
        out.iter()
            .filter_map(|o| match o {
                Output::Send(m) => Some(m.to_wire()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn start_sends_pass_then_cap_nick_user() {
        let mut s = Session::new("net", SessionConfig { password: Some("pw".into()), ..cfg() });
        assert_eq!(sent(&s.start()), ["PASS pw", "CAP LS 302", "NICK alice", "USER alice 0 * Alice"]);
    }

    #[test]
    fn negotiates_caps_then_sasl_then_joins() {
        let mut s = Session::new("net", SessionConfig { sasl: Some(SaslPlain { username: "alice".into(), password: "hunter22".into() }), ..cfg() });
        s.start();
        assert!(sent(&feed(&mut s, ":srv CAP * LS * :sasl=PLAIN,EXTERNAL server-time")).is_empty());
        assert_eq!(sent(&feed(&mut s, ":srv CAP * LS :echo-message message-tags")), ["CAP REQ :message-tags server-time echo-message sasl"]);
        assert_eq!(sent(&feed(&mut s, ":srv CAP alice ACK :message-tags server-time echo-message sasl")), ["AUTHENTICATE PLAIN"]);
        assert_eq!(sent(&feed(&mut s, "AUTHENTICATE +")), [format!("AUTHENTICATE {}", sasl::plain("", "alice", "hunter22"))]);
        assert!(sent(&feed(&mut s, ":srv 900 alice alice!a@h alice :You are now logged in")).is_empty());
        assert_eq!(sent(&feed(&mut s, ":srv 903 alice :SASL authentication successful")), ["CAP END"]);
        let out = feed(&mut s, ":srv 001 alice :Welcome");
        assert_eq!(sent(&out), ["JOIN #test"]);
        assert!(out.contains(&Output::Event(Event::Status { network: "net".into(), status: ConnStatus::Connected { nick: "alice".into() } })));
        assert!(s.caps().is_enabled("echo-message"));
    }

    fn presented() -> Option<PresentedCert> {
        Some(PresentedCert { path: "/c/net.pem".into(), fingerprint: "ab".repeat(32) })
    }

    fn plain() -> Option<SaslPlain> {
        Some(SaslPlain { username: "alice".into(), password: "hunter22".into() })
    }

    /// Through CAP to the SASL step, with `ls` as the server's caps.
    fn to_sasl(cert: Option<PresentedCert>, sasl: Option<SaslPlain>, ls: &str) -> (Session, Vec<String>) {
        let mut s = Session::new("net", SessionConfig { cert, sasl, ..cfg() });
        s.start();
        feed(&mut s, &format!(":srv CAP * LS :{ls}"));
        let acked: Vec<&str> = ls.split(' ').map(|c| c.split('=').next().unwrap()).collect();
        let out = sent(&feed(&mut s, &format!(":srv CAP alice ACK :{}", acked.join(" "))));
        (s, out)
    }

    #[test]
    fn a_presented_cert_logs_in_by_external() {
        let (mut s, out) = to_sasl(presented(), None, "sasl=PLAIN,EXTERNAL");
        assert_eq!(out, ["AUTHENTICATE EXTERNAL"]);
        assert_eq!(sent(&feed(&mut s, "AUTHENTICATE +")), ["AUTHENTICATE +"]);
        feed(&mut s, ":srv 900 alice alice!a@h alice :You are now logged in as alice");
        assert_eq!(sent(&feed(&mut s, ":srv 903 alice :SASL authentication successful")), ["CAP END"]);
        assert_eq!((s.login(), s.account()), (Login::External, Some("alice")));
        // A bare `sasl` (no list) may offer it too.
        assert_eq!(to_sasl(presented(), None, "sasl").1, ["AUTHENTICATE EXTERNAL"]);
    }

    #[test]
    fn external_not_offered_uses_plain_or_nothing() {
        assert_eq!(to_sasl(presented(), plain(), "sasl=PLAIN").1, ["AUTHENTICATE PLAIN"]);
        // A cert alone and no EXTERNAL: register without SASL.
        assert_eq!(to_sasl(presented(), None, "sasl=PLAIN").1, ["CAP END"]);
        assert_eq!(to_sasl(presented(), None, "server-time").1, ["CAP END"]);
        // No cert: PLAIN, as before.
        assert_eq!(to_sasl(None, plain(), "sasl=PLAIN,EXTERNAL").1, ["AUTHENTICATE PLAIN"]);
    }

    #[test]
    fn a_refused_cert_falls_back_to_the_password() {
        let (mut s, _) = to_sasl(presented(), plain(), "sasl=PLAIN,EXTERNAL");
        feed(&mut s, "AUTHENTICATE +");
        let out = feed(&mut s, ":srv 904 alice :SASL authentication failed");
        assert_eq!(sent(&out), ["AUTHENTICATE PLAIN"]);
        let (t, l) = lines(&out).remove(0);
        assert_eq!((t, l.text.as_str()), (Target::Server, "The server refused the certificate (/c/net.pem); logging in with your password."));
        assert_eq!(sent(&feed(&mut s, "AUTHENTICATE +")), [format!("AUTHENTICATE {}", sasl::plain("", "alice", "hunter22"))]);
        assert_eq!(sent(&feed(&mut s, ":srv 903 alice :ok")), ["CAP END"]);
        assert_eq!(s.login(), Login::PlainAfterRefusal);
    }

    #[test]
    fn a_refused_cert_without_a_password_stops() {
        let (mut s, _) = to_sasl(presented(), None, "sasl=EXTERNAL");
        feed(&mut s, "AUTHENTICATE +");
        let out = feed(&mut s, ":srv 904 alice :SASL authentication failed");
        assert!(out.contains(&Output::Stop("the server refused the certificate in /c/net.pem".into())), "{out:?}");
    }

    #[test]
    fn a_cert_alone_never_stops_a_server_without_sasl() {
        let mut s = Session::new("net", SessionConfig { cert: presented(), ..cfg() });
        s.start();
        let out = feed(&mut s, ":srv 001 alice :Welcome");
        assert!(!out.iter().any(|o| matches!(o, Output::Stop(_))), "{out:?}");
        assert_eq!(s.login(), Login::None);
    }

    #[test]
    fn plain_login_is_recorded() {
        let (mut s, _) = to_sasl(None, plain(), "sasl=PLAIN");
        feed(&mut s, "AUTHENTICATE +");
        feed(&mut s, ":srv 900 alice alice!a@h alice :You are now logged in as alice");
        feed(&mut s, ":srv 903 alice :ok");
        assert_eq!((s.login(), s.account()), (Login::Plain, Some("alice")));
        feed(&mut s, ":srv 901 alice alice!a@h :You are now logged out");
        assert_eq!(s.account(), None);
    }

    #[test]
    fn welcome_before_sasl_stops() {
        let mut s = Session::new("net", SessionConfig { sasl: Some(SaslPlain { username: "alice".into(), password: "pw".into() }), ..cfg() });
        s.start();
        let out = feed(&mut s, ":srv 001 alice :Welcome");
        assert!(out.contains(&Output::Stop("server registered us before SASL finished".into())), "{out:?}");
        assert!(sent(&out).is_empty(), "{out:?}");
        assert!(!out.iter().any(|o| matches!(o, Output::Event(_))), "{out:?}");
    }

    #[test]
    fn sasl_failure_stops() {
        let mut s = Session::new("net", SessionConfig { sasl: Some(SaslPlain { username: "alice".into(), password: "bad".into() }), ..cfg() });
        s.start();
        feed(&mut s, ":srv CAP * LS :sasl");
        feed(&mut s, ":srv CAP alice ACK :sasl");
        feed(&mut s, "AUTHENTICATE +");
        let out = feed(&mut s, ":srv 904 alice :SASL authentication failed");
        assert!(out.iter().any(|o| matches!(o, Output::Stop(r) if r.contains("SASL"))), "{out:?}");
    }

    #[test]
    fn sasl_configured_but_not_offered_stops() {
        let mut s = Session::new("net", SessionConfig { sasl: Some(SaslPlain { username: "a".into(), password: "b".into() }), ..cfg() });
        s.start();
        feed(&mut s, ":srv CAP * LS :server-time");
        let out = feed(&mut s, ":srv CAP alice ACK :server-time");
        assert!(out.iter().any(|o| matches!(o, Output::Stop(_))), "{out:?}");
    }

    #[test]
    fn no_wanted_caps_ends_negotiation() {
        let mut s = Session::new("net", cfg());
        s.start();
        assert_eq!(sent(&feed(&mut s, ":srv CAP * LS :ergo.chat/nope")), ["CAP END"]);
    }

    #[test]
    fn nak_ends_negotiation() {
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, ":srv CAP * LS :batch");
        assert_eq!(sent(&feed(&mut s, ":srv CAP alice NAK :batch")), ["CAP END"]);
    }

    #[test]
    fn nick_in_use_tries_alternatives() {
        let mut s = Session::new("net", cfg());
        s.start();
        assert_eq!(sent(&feed(&mut s, ":srv 433 * alice :Nickname is already in use")), ["NICK alice2"]);
        assert_eq!(sent(&feed(&mut s, ":srv 433 * alice2 :Nickname is already in use")), ["NICK alice2_"]);
    }

    #[test]
    fn answers_ping() {
        let mut s = Session::new("net", cfg());
        assert_eq!(sent(&feed(&mut s, "PING :abc")), ["PONG abc"]);
    }

    #[test]
    fn cap_new_and_del_after_registration() {
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, ":srv CAP * LS :server-time");
        feed(&mut s, ":srv CAP alice ACK :server-time");
        feed(&mut s, ":srv 001 alice :hi");
        assert_eq!(sent(&feed(&mut s, ":srv CAP alice NEW :batch")), ["CAP REQ batch"]);
        feed(&mut s, ":srv CAP alice ACK :batch");
        assert!(s.caps().is_enabled("batch"));
        feed(&mut s, ":srv CAP alice DEL :batch");
        assert!(!s.caps().is_enabled("batch"));
    }

    #[test]
    fn debug_redacts_passwords() {
        let c = SessionConfig { password: Some("srvsecret".into()), sasl: Some(SaslPlain { username: "a".into(), password: "saslsecret".into() }), ..cfg() };
        let d = format!("{c:?}");
        assert!(!d.contains("srvsecret") && !d.contains("saslsecret"), "{d}");
        assert!(d.contains("<redacted>"));
    }

    #[test]
    fn nick_in_use_is_bounded() {
        let mut s = Session::new("net", cfg());
        s.start();
        let mut nicks = Vec::new();
        for _ in 0..4 {
            nicks.extend(sent(&feed(&mut s, ":srv 433 * x :in use")));
        }
        assert_eq!(nicks, ["NICK alice2", "NICK alice2_", "NICK alice2__", "NICK alice2___"]);
        let out = feed(&mut s, ":srv 433 * x :in use");
        assert!(sent(&out).is_empty());
        assert!(out.contains(&Output::Stop("no usable nickname".into())));
    }

    #[test]
    fn erroneous_nick_without_alts_stops() {
        let mut s = Session::new("net", SessionConfig { alt_nicks: vec![], ..cfg() });
        s.start();
        let out = feed(&mut s, ":srv 432 * bad :Erroneous nickname");
        assert!(sent(&out).is_empty());
        assert!(out.contains(&Output::Stop("no usable nickname".into())));
    }

    #[test]
    fn sasl_success_ignored_outside_sasl() {
        let mut s = Session::new("net", cfg());
        s.start();
        assert!(sent(&feed(&mut s, ":srv 903 alice :ok")).is_empty());
    }

    fn registered(caps: &str) -> Session {
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, &format!(":srv CAP * LS :{caps}"));
        feed(&mut s, &format!(":srv CAP alice ACK :{caps}"));
        feed(&mut s, ":srv 001 alice :hi");
        feed(&mut s, ":srv 005 alice CHANTYPES=# PREFIX=(ov)@+ :are supported");
        s
    }

    fn lines(out: &[Output]) -> Vec<(Target, Line)> {
        out.iter()
            .filter_map(|o| match o {
                Output::Event(Event::Line { target, line, .. }) => Some((target.clone(), line.clone())),
                _ => None,
            })
            .collect()
    }

    const ECHO: &str = "message-tags server-time echo-message";

    #[test]
    fn channel_message_uses_server_time_and_msgid() {
        let mut s = registered(ECHO);
        let out = feed(&mut s, "@time=2026-10-22T10:00:00.000Z;msgid=abc :bob!b@h PRIVMSG #test :hello there");
        let (t, l) = &lines(&out)[0];
        assert_eq!(*t, Target::Channel("#test".into()));
        assert_eq!(l.time, "2026-10-22T10:00:00Z".parse::<DateTime<Utc>>().unwrap());
        assert_eq!(l.msgid.as_deref(), Some("abc"));
        assert_eq!((l.kind, l.nick.as_deref(), l.text.as_str(), l.own), (LineKind::Privmsg, Some("bob"), "hello there", false));
    }

    #[test]
    fn missing_time_tag_uses_receive_time() {
        let mut s = registered(ECHO);
        assert_eq!(lines(&feed(&mut s, ":bob!b@h PRIVMSG #test :x"))[0].1.time, now());
    }

    #[test]
    fn dms_route_to_the_other_party() {
        let mut s = registered(ECHO);
        let (t, l) = lines(&feed(&mut s, ":bob!b@h PRIVMSG alice :psst")).remove(0);
        assert_eq!((t, l.own), (Target::Query("bob".into()), false));
        let (t, l) = lines(&feed(&mut s, ":alice!a@h PRIVMSG bob :hey")).remove(0);
        assert_eq!((t, l.own), (Target::Query("bob".into()), true));
    }

    #[test]
    fn a_bridge_relays_lines_as_their_authors() {
        let mut s = registered(ECHO);
        s.cfg.bridges = vec!["IrcBot".into()];
        let said = |s: &mut Session, line: &str| {
            let (t, l) = lines(&feed(s, line)).remove(0);
            (t, l.kind, l.nick.unwrap_or_default(), l.text, l.via)
        };
        let chan = Target::Channel("#test".into());
        // Listed (in any case): the relayed name and text, zero-width gone.
        let got = said(&mut s, ":ircbot!b@h PRIVMSG #test :<ha\u{200B}cker> The only drawback");
        assert_eq!(got, (chan.clone(), LineKind::Privmsg, "hacker".into(), "The only drawback".into(), Some("ircbot".into())));
        let got = said(&mut s, ":IrcBot!b@h PRIVMSG #test :* hacker waves");
        assert_eq!(got, (chan.clone(), LineKind::Action, "hacker".into(), "waves".into(), Some("IrcBot".into())));
        // The bot's own words and its own CTCP ACTION stay its.
        let got = said(&mut s, ":IrcBot!b@h PRIVMSG #test :Bridge restarted");
        assert_eq!(got, (chan.clone(), LineKind::Privmsg, "IrcBot".into(), "Bridge restarted".into(), None));
        let got = said(&mut s, ":IrcBot!b@h PRIVMSG #test :\x01ACTION <hacker> waves\x01");
        assert_eq!(got, (chan.clone(), LineKind::Action, "IrcBot".into(), "<hacker> waves".into(), None));
        // An unlisted nick is never unwrapped.
        let got = said(&mut s, ":OtherBot!b@h PRIVMSG #test :<hacker> hi");
        assert_eq!(got, (chan.clone(), LineKind::Privmsg, "OtherBot".into(), "<hacker> hi".into(), None));
        // The bot itself is still the peer seen.
        assert_eq!(peers(&feed(&mut s, ":IrcBot!b@h PRIVMSG #test :<hacker> x"))[0].0, "IrcBot");
    }

    #[test]
    fn actions_notices_and_ctcp() {
        let mut s = registered(ECHO);
        let (_, l) = lines(&feed(&mut s, ":bob!b@h PRIVMSG #test :\x01ACTION waves\x01")).remove(0);
        assert_eq!((l.kind, l.text.as_str()), (LineKind::Action, "waves"));
        let (t, l) = lines(&feed(&mut s, ":srv NOTICE alice :server says hi")).remove(0);
        assert_eq!((t, l.kind), (Target::Server, LineKind::Notice));
        let (t, _) = lines(&feed(&mut s, ":NickServ!NickServ@services NOTICE alice :You are now identified")).remove(0);
        assert_eq!(t, Target::Query("NickServ".into()));
        assert!(lines(&feed(&mut s, ":bob!b@h PRIVMSG alice :\x01VERSION\x01")).is_empty());
    }

    #[test]
    fn say_with_echo_message_shows_a_pending_line() {
        let mut s = registered(ECHO);
        let out = s.command(Command::Say { network: "net".into(), target: "#test".into(), text: "hi".into() }, now());
        assert_eq!(sent(&out), ["PRIVMSG #test hi"]);
        let (t, l) = lines(&out).remove(0);
        assert_eq!((t, l.own, l.delivery, l.text.as_str()), (Target::Channel("#test".into()), true, Delivery::Pending, "hi"));
    }

    #[test]
    fn say_without_echo_message_shows_locally() {
        let mut s = registered("server-time");
        let out = s.command(Command::Say { network: "net".into(), target: "#test".into(), text: "hi".into() }, now());
        let (t, l) = lines(&out).remove(0);
        assert_eq!((t, l.own, l.nick.as_deref(), l.delivery), (Target::Channel("#test".into()), true, Some("alice"), Delivery::Sent));
    }

    fn peers(out: &[Output]) -> Vec<(String, PeerChange)> {
        out.iter()
            .filter_map(|o| match o {
                Output::Event(Event::Peer { nick, change, .. }) => Some((nick.clone(), change.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn other_people_are_tracked() {
        let mut s = registered(ECHO);
        feed(&mut s, ":alice!a@h JOIN #test");
        let seen = |host: Option<&str>| PeerChange::Seen { host: host.map(Into::into) };
        assert_eq!(peers(&feed(&mut s, ":srv 353 alice = #test :alice @bob")), [("bob".to_owned(), seen(None))]);
        assert_eq!(peers(&feed(&mut s, ":carol!c@h.example JOIN #test")), [("carol".to_owned(), seen(Some("c@h.example")))]);
        assert_eq!(peers(&feed(&mut s, ":dan!d@h PRIVMSG alice :hi")), [("dan".to_owned(), seen(Some("d@h")))]);
        assert_eq!(peers(&feed(&mut s, ":bob!b@h AWAY :lunch")), [("bob".to_owned(), PeerChange::Away(Some("lunch".into())))]);
        assert_eq!(peers(&feed(&mut s, ":bob!b@h AWAY")), [("bob".to_owned(), PeerChange::Away(None))]);
        assert_eq!(peers(&feed(&mut s, ":srv 301 alice dan :gone fishing")), [("dan".to_owned(), PeerChange::Away(Some("gone fishing".into())))]);
        assert_eq!(peers(&feed(&mut s, ":carol!c@h NICK carla")), [("carol".to_owned(), PeerChange::Renamed("carla".into()))]);
        assert_eq!(peers(&feed(&mut s, ":bob!b@h QUIT :bye")), [("bob".to_owned(), PeerChange::Quit("bye".into()))]);
        // Our own comings and goings are not a peer's.
        assert!(peers(&feed(&mut s, ":alice!a@h NICK alicia")).is_empty());
        assert!(peers(&feed(&mut s, ":alicia!a@h PRIVMSG #test :mine")).is_empty());
    }

    #[test]
    fn long_and_multiline_say_is_split() {
        let mut s = registered(ECHO);
        let out = s.command(Command::Say { network: "net".into(), target: "#test".into(), text: format!("{}\nsecond", "a".repeat(1000)) }, now());
        let msgs = sent(&out);
        assert_eq!(msgs.len(), 4);
        assert!(msgs.iter().all(|m| m.len() + 2 + 1 + "alice".len() + 75 < 512), "{msgs:?}");
        assert_eq!(msgs[3], "PRIVMSG #test second");
    }

    /// Registered with echo-message, batch and `draft/multiline=<value>`.
    fn multiline(value: &str) -> Session {
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, &format!(":srv CAP * LS :message-tags server-time echo-message batch draft/multiline={value}"));
        feed(&mut s, ":srv CAP alice ACK :message-tags server-time echo-message batch draft/multiline");
        feed(&mut s, ":srv 001 alice :hi");
        feed(&mut s, ":srv 005 alice CHANTYPES=# PREFIX=(ov)@+ :are supported");
        s
    }

    fn say(s: &mut Session, text: &str) -> Vec<Output> {
        s.command(Command::Say { network: "net".into(), target: "#test".into(), text: text.into() }, now())
    }

    fn react_cmd(parent: &str, add: bool) -> Command {
        Command::React { network: "net".into(), target: "#test".into(), parent: parent.into(), emoji: "🎉".into(), add }
    }

    #[test]
    fn a_reaction_goes_as_a_tagmsg_and_shows_on_its_echo() {
        let mut s = registered(TAGS);
        let out = s.command(react_cmd("m1", true), now());
        assert_eq!(sent(&out), ["@+draft/react=🎉;+draft/reply=m1 TAGMSG #test"]);
        assert!(reactions(&out).is_empty(), "with echo-message the echo shows it");
        let off = s.command(react_cmd("m1", false), now());
        assert_eq!(sent(&off), ["@+draft/unreact=🎉;+draft/reply=m1 TAGMSG #test"]);
    }

    #[test]
    fn without_echo_a_reaction_shows_at_once() {
        let mut s = registered("message-tags server-time");
        let out = s.command(react_cmd("m1", true), now());
        assert_eq!(reactions(&out), [(Target::Channel("#test".into()), "m1".into(), "🎉".into(), "alice".into(), true)]);
    }

    #[test]
    fn reactions_and_replies_are_refused_without_tags_or_to_a_made_up_id() {
        let mut s = registered("server-time echo-message");
        let out = s.command(react_cmd("m1", true), now());
        assert!(sent(&out).is_empty());
        assert!(lines(&out).iter().any(|(_, l)| l.kind == LineKind::Error && l.text.contains("message-tags")), "{out:?}");
        let mut s = registered(TAGS);
        let out = s.command(react_cmd("hirc:0123456789abcdef", true), now());
        assert!(sent(&out).is_empty());
        let reply = Command::Reply { network: "net".into(), target: "#test".into(), parent: "hirc:0123456789abcdef".into(), text: "hi".into() };
        assert!(sent(&s.command(reply, now())).is_empty());
    }

    #[test]
    fn a_reply_carries_its_parent_on_the_first_line_only() {
        let mut s = registered(TAGS);
        let text = format!("bob:{}", "a".repeat(600));
        let out = s.command(Command::Reply { network: "net".into(), target: "#test".into(), parent: "m1".into(), text }, now());
        let sent = sent(&out);
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent[0].starts_with("@+draft/reply=m1 PRIVMSG #test bob:aaa"), "{}", sent[0]);
        assert!(sent[1].starts_with("PRIVMSG #test a"), "{}", sent[1]);
        // The pending copy shows the quote at once.
        assert_eq!(lines(&out)[0].1.reply_to.as_deref(), Some("m1"));
    }

    #[test]
    fn a_multiline_reply_tags_the_batch() {
        let mut s = multiline("max-bytes=4096,max-lines=24");
        let out = s.command(Command::Reply { network: "net".into(), target: "#test".into(), parent: "m1".into(), text: "one\ntwo".into() }, now());
        let sent = sent(&out);
        assert!(sent[0].starts_with("@+draft/reply=m1 BATCH +"), "{sent:?}");
        assert!(sent[1..].iter().all(|l| !l.contains("draft/reply")), "{sent:?}");
    }

    #[test]
    fn multiline_limits_are_the_servers_and_reach_the_ui() {
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, ":srv CAP * LS :message-tags batch draft/multiline=max-bytes=4096,max-lines=24");
        let out = feed(&mut s, ":srv CAP alice ACK :message-tags batch draft/multiline");
        let limits = Some(Limits { max_bytes: 4096, max_lines: Some(24) });
        assert!(out.contains(&Output::Event(Event::Multiline { network: "net".into(), limits })), "{out:?}");
        assert_eq!(s.multiline(), limits);
        let out = feed(&mut s, ":srv CAP alice DEL :draft/multiline");
        assert!(out.contains(&Output::Event(Event::Multiline { network: "net".into(), limits: None })), "{out:?}");
        // Without batch the cap is no use; a garbled value is none either.
        assert_eq!(multiline("max-lines=5").multiline(), None);
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, ":srv CAP * LS :message-tags draft/multiline=max-bytes=4096");
        feed(&mut s, ":srv CAP alice ACK :message-tags draft/multiline");
        assert_eq!(s.multiline(), None);
    }

    #[test]
    fn multiline_say_is_one_batch_shown_as_one_pending_line() {
        let mut s = multiline("max-bytes=4096,max-lines=24");
        let out = say(&mut s, "one\n\nthree");
        assert_eq!(
            sent(&out),
            [
                "BATCH +hirc1 draft/multiline #test",
                "@batch=hirc1 PRIVMSG #test one",
                "@batch=hirc1 PRIVMSG #test :",
                "@batch=hirc1 PRIVMSG #test three",
                "BATCH -hirc1",
            ]
        );
        let shown = lines(&out);
        assert_eq!(shown.len(), 1);
        assert_eq!((shown[0].1.text.as_str(), shown[0].1.delivery), ("one\n\nthree", Delivery::Pending));
        // A second send gets a ref of its own.
        assert_eq!(sent(&say(&mut s, "a\nb"))[0], "BATCH +hirc2 draft/multiline #test");
    }

    #[test]
    fn single_line_say_stays_a_plain_privmsg() {
        let mut s = multiline("max-bytes=4096");
        assert_eq!(sent(&say(&mut s, "\nhi\n")), ["PRIVMSG #test hi"]);
    }

    #[test]
    fn a_long_line_in_a_batch_continues_with_concat() {
        let mut s = multiline("max-bytes=4096");
        let long = format!("{} {}", "a".repeat(300), "b".repeat(300));
        let msgs = sent(&say(&mut s, &format!("{long}\nend")));
        assert_eq!(msgs.len(), 5, "{msgs:?}");
        assert_eq!(msgs[1], format!("@batch=hirc1 PRIVMSG #test :{} ", "a".repeat(300)));
        assert_eq!(msgs[2], format!("@batch=hirc1;draft/multiline-concat PRIVMSG #test {}", "b".repeat(300)));
        assert_eq!(msgs[3], "@batch=hirc1 PRIVMSG #test end");
    }

    #[test]
    fn multiline_say_splits_into_batches_by_max_lines_and_max_bytes() {
        let mut s = multiline("max-bytes=4096,max-lines=2");
        let out = say(&mut s, "1\n2\n3");
        let msgs = sent(&out);
        assert_eq!(msgs.iter().filter(|m| m.starts_with("BATCH +")).count(), 2, "{msgs:?}");
        assert_eq!(msgs[3], "BATCH -hirc1");
        assert_eq!(msgs[4], "BATCH +hirc2 draft/multiline #test");
        let shown: Vec<String> = lines(&out).into_iter().map(|(_, l)| l.text).collect();
        assert_eq!(shown, ["1\n2", "3"]);

        let mut s = multiline("max-bytes=10");
        let shown: Vec<String> = lines(&say(&mut s, "aaaaa\nbbbbb\nccccc")).into_iter().map(|(_, l)| l.text).collect();
        assert_eq!(shown, ["aaaaa\nbbbbb", "ccccc"]);
    }

    #[test]
    fn without_the_cap_each_line_is_its_own_privmsg() {
        let mut s = registered(ECHO);
        assert_eq!(sent(&say(&mut s, "one\n\ntwo")), ["PRIVMSG #test one", "PRIVMSG #test two"]);
    }

    #[test]
    fn a_received_batch_is_one_message() {
        let mut s = multiline("max-bytes=4096");
        assert!(feed(&mut s, "@time=2026-10-22T10:00:00.000Z;msgid=m1 :bob!b@h BATCH +x draft/multiline #test").is_empty());
        assert!(feed(&mut s, "@batch=x :bob!b@h PRIVMSG #test :first ").is_empty());
        assert!(feed(&mut s, "@batch=x;draft/multiline-concat :bob!b@h PRIVMSG #test :half").is_empty());
        assert!(feed(&mut s, "@batch=x :bob!b@h PRIVMSG #test :").is_empty());
        assert!(feed(&mut s, "@batch=x :bob!b@h PRIVMSG #test :last").is_empty());
        let got = lines(&feed(&mut s, ":bob!b@h BATCH -x"));
        assert_eq!(got.len(), 1);
        let (t, l) = &got[0];
        assert_eq!(*t, Target::Channel("#test".into()));
        assert_eq!((l.nick.as_deref(), l.text.as_str(), l.msgid.as_deref()), (Some("bob"), "first half\n\nlast", Some("m1")));
        assert_eq!(l.time, "2026-10-22T10:00:00Z".parse::<DateTime<Utc>>().unwrap());
    }

    #[test]
    fn other_batches_pass_through() {
        let mut s = multiline("max-bytes=4096");
        feed(&mut s, ":srv BATCH +n netsplit irc.a irc.b");
        assert_eq!(lines(&feed(&mut s, "@batch=n :bob!b@h PRIVMSG #test :still here")).len(), 1);
        assert!(lines(&feed(&mut s, ":srv BATCH -n")).is_empty());
    }

    #[test]
    fn every_batch_is_tracked_with_its_nesting() {
        let mut s = multiline("max-bytes=4096");
        feed(&mut s, "@label=hl1 :srv BATCH +lr labeled-response");
        feed(&mut s, "@batch=lr :srv BATCH +h chathistory #test");
        assert_eq!(s.batches.enclosing("h", "chathistory").as_deref(), Some("h"));
        assert_eq!(s.batches.label("h").as_deref(), Some("hl1"));
        feed(&mut s, ":srv BATCH -h");
        assert_eq!(s.batches.get("h"), None);
        assert!(s.batches.get("lr").is_some());
        // A new connection forgets them all.
        s.start();
        assert_eq!(s.batches.get("lr"), None);
    }

    /// Registered with history on: batch, labeled-response and chathistory
    /// (plus `extra` caps), a page of 20, the server's `CHATHISTORY=limit`,
    /// and `book` carried in. What registration sends is dropped.
    pub(crate) fn historied(extra: &str, limit: usize, book: Book) -> Session {
        let mut s = Session::new("net", SessionConfig { history_page: Some(20), ..cfg() }).with_book(book);
        s.start();
        let ls = format!("message-tags server-time echo-message batch labeled-response draft/chathistory {extra}");
        let ack: Vec<&str> = ls.split_whitespace().map(|c| c.split_once('=').map_or(c, |(k, _)| k)).collect();
        feed(&mut s, &format!(":srv CAP * LS :{}", ls.trim()));
        feed(&mut s, &format!(":srv CAP alice ACK :{}", ack.join(" ")));
        feed(&mut s, ":srv 001 alice :hi");
        feed(&mut s, &format!(":srv 005 alice CHANTYPES=# CHATHISTORY={limit} :are supported"));
        // End of MOTD asks for TARGETS: nobody wrote, so each test starts
        // with nothing in flight.
        let out = feed(&mut s, ":srv 376 alice :End of MOTD");
        let targets = out.iter().find_map(|o| match o {
            Output::Send(m) if m.command == "CHATHISTORY" && m.params.first().map(String::as_str) == Some("TARGETS") => m.tag("label").map(str::to_owned),
            _ => None,
        });
        if let Some(label) = targets {
            feed(&mut s, &format!("@label={label} :srv ACK"));
        }
        s
    }

    /// The one CHATHISTORY line in `out`, without its label, and the label.
    pub(crate) fn asked(out: &[Output]) -> (String, String) {
        let ms: Vec<&Message> = out
            .iter()
            .filter_map(|o| match o {
                Output::Send(m) if m.command == "CHATHISTORY" => Some(m),
                _ => None,
            })
            .collect();
        let [m] = ms.as_slice() else { panic!("want one CHATHISTORY in {out:?}") };
        let label = m.tag("label").unwrap_or_default().to_owned();
        let bare = Message { tags: m.tags.iter().filter(|(k, _)| k != "label").cloned().collect(), ..(*m).clone() };
        (bare.to_wire(), label)
    }

    pub(crate) fn histories(out: &[Output]) -> Vec<(Target, Vec<Line>, bool)> {
        out.iter()
            .filter_map(|o| match o {
                Output::Event(Event::History { target, lines, start, .. }) => Some((target.clone(), lines.clone(), *start)),
                _ => None,
            })
            .collect()
    }

    fn texts(lines: &[Line]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    fn older(s: &mut Session, target: &str) -> Vec<Output> {
        s.command(Command::Older { network: "net".into(), target: target.into() }, now())
    }

    #[test]
    fn our_join_asks_for_the_latest_page_with_a_label() {
        let mut s = historied("", 50, Book::default());
        let out = feed(&mut s, ":alice!a@h JOIN #test");
        let (wire, label) = asked(&out);
        assert_eq!(wire, "CHATHISTORY LATEST #test * 20");
        assert!(label.starts_with("hl"), "{label:?}");
        // The page is the server's limit when that is smaller.
        let mut s = historied("", 5, Book::default());
        assert_eq!(asked(&feed(&mut s, ":alice!a@h JOIN #test")).0, "CHATHISTORY LATEST #test * 5");
    }

    fn reactions(out: &[Output]) -> Vec<(Target, String, String, String, bool)> {
        out.iter()
            .filter_map(|o| match o {
                Output::Event(Event::Reaction { target, parent, emoji, nick, add, .. }) => {
                    Some((target.clone(), parent.clone(), emoji.clone(), nick.clone(), *add))
                }
                _ => None,
            })
            .collect()
    }

    const TAGS: &str = "message-tags server-time echo-message batch";

    #[test]
    fn a_react_tagmsg_is_a_reaction_where_its_privmsg_would_go() {
        let mut s = registered(TAGS);
        let chan = feed(&mut s, "@time=2026-01-01T00:00:01.000Z;+draft/react=👍;+draft/reply=m1 :bob!b@h TAGMSG #test");
        assert_eq!(reactions(&chan), [(Target::Channel("#test".into()), "m1".into(), "👍".into(), "bob".into(), true)]);
        let dm = feed(&mut s, "@+draft/unreact=👍;+draft/reply=m2 :bob!b@h TAGMSG alice");
        assert_eq!(reactions(&dm), [(Target::Query("bob".into()), "m2".into(), "👍".into(), "bob".into(), false)]);
        // A shortcode for a value shows as its emoji.
        let code = feed(&mut s, "@+draft/react=:tada:;+draft/reply=m1 :bob!b@h TAGMSG #test");
        assert_eq!(reactions(&code)[0].2, "🎉");
        // No parent, no emoji, typing: nothing.
        for line in ["@+draft/react=👍 :bob!b@h TAGMSG #test", "@+draft/react=;+draft/reply=m1 :bob!b@h TAGMSG #test", "@+typing=active :bob!b@h TAGMSG #test"]
        {
            assert!(feed(&mut s, line).is_empty(), "{line}");
        }
    }

    #[test]
    fn a_reaction_too_long_or_with_spaces_or_controls_goes_nowhere() {
        let mut s = registered(TAGS);
        let long = "x".repeat(65);
        for value in [long.as_str(), "a\\sb", "a\tb", "a\u{7}b", "a\u{85}b", "a\u{2003}b"] {
            for tag in ["+draft/react", "+draft/unreact"] {
                let line = format!("@{tag}={value};+draft/reply=m1 :bob!b@h TAGMSG #test");
                assert!(feed(&mut s, &line).is_empty(), "{line}");
            }
        }
        // 64 bytes is still one.
        let most = "x".repeat(64);
        assert_eq!(reactions(&feed(&mut s, &format!("@+draft/react={most};+draft/reply=m1 :bob!b@h TAGMSG #test"))).len(), 1);
    }

    #[test]
    fn a_reply_keeps_what_it_answers() {
        let mut s = registered(TAGS);
        let out = feed(&mut s, "@msgid=m2;+draft/reply=m1 :bob!b@h PRIVMSG #test :the usual");
        assert_eq!(lines(&out)[0].1.reply_to.as_deref(), Some("m1"));
    }

    #[test]
    fn a_multiline_reply_keeps_what_it_answers() {
        let mut s = registered("message-tags server-time echo-message batch draft/multiline");
        feed(&mut s, "@msgid=m2;+draft/reply=m1 :bob!b@h BATCH +ml draft/multiline #test");
        feed(&mut s, "@batch=ml :bob!b@h PRIVMSG #test :one");
        feed(&mut s, "@batch=ml :bob!b@h PRIVMSG #test :two");
        let out = feed(&mut s, ":bob!b@h BATCH -ml");
        assert_eq!(lines(&out)[0].1.reply_to.as_deref(), Some("m1"));
    }

    #[test]
    fn message_tags_on_and_off_is_said() {
        let mut s = registered("server-time");
        let new = feed(&mut s, ":srv CAP alice NEW :message-tags");
        assert!(sent(&new).iter().any(|l| l.contains("message-tags")));
        let ack = feed(&mut s, ":srv CAP alice ACK :message-tags");
        assert!(ack.contains(&Output::Event(Event::Tags { network: "net".into(), on: true })), "{ack:?}");
        let del = feed(&mut s, ":srv CAP alice DEL :message-tags");
        assert!(del.contains(&Output::Event(Event::Tags { network: "net".into(), on: false })), "{del:?}");
    }

    #[test]
    fn reactions_in_a_history_page_follow_the_page() {
        // A limit of 2: one line and one TAGMSG make a full page, so the
        // server had more and the page is not the start of history.
        let mut s = historied("", 2, held());
        let (_, label) = asked(&older(&mut s, "#test"));
        feed(&mut s, &format!("@label={label} :srv BATCH +h chathistory #test"));
        assert!(feed(&mut s, "@batch=h;time=2026-10-22T09:00:00.000Z;msgid=m1 :bob!b@h PRIVMSG #test :hello").is_empty());
        assert!(feed(&mut s, "@batch=h;time=2026-10-22T09:01:00.000Z;msgid=t1;+draft/react=👍;+draft/reply=m1 :bob!b@h TAGMSG #test").is_empty());
        let out = feed(&mut s, ":srv BATCH -h");
        let got = histories(&out);
        let [(target, page, start)] = got.as_slice() else { panic!("{got:?}") };
        assert_eq!((target, *start), (&Target::Channel("#test".into()), false));
        assert_eq!(page.iter().map(|l| l.msgid.as_deref()).collect::<Vec<_>>(), [Some("m1")]);
        assert_eq!(reactions(&out), [(Target::Channel("#test".into()), "m1".into(), "👍".into(), "bob".into(), true)]);
        let history_at = out.iter().position(|o| matches!(o, Output::Event(Event::History { .. }))).unwrap();
        let reaction_at = out.iter().position(|o| matches!(o, Output::Event(Event::Reaction { .. }))).unwrap();
        assert!(history_at < reaction_at, "{out:?}");
    }

    #[test]
    fn a_history_batch_is_one_page_of_replayed_lines() {
        let mut s = historied("", 50, Book::default());
        let (_, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        feed(&mut s, &format!("@label={label} :srv BATCH +h chathistory #test"));
        for (i, text) in ["one", "two"].iter().enumerate() {
            let out = feed(&mut s, &format!("@batch=h;time=2026-10-22T10:00:0{i}.000Z;msgid=m{i} :bob!b@h PRIVMSG #test :{text}"));
            assert!(out.is_empty(), "history is not news: {out:?}");
        }
        let got = histories(&feed(&mut s, ":srv BATCH -h"));
        let [(target, lines, start)] = got.as_slice() else { panic!("{got:?}") };
        assert_eq!((target, *start), (&Target::Channel("#test".into()), false));
        assert_eq!(texts(lines), ["one", "two"]);
        assert!(lines.iter().all(|l| l.replayed));
        // Scrolling up asks for what is before the oldest.
        assert_eq!(asked(&older(&mut s, "#test")).0, "CHATHISTORY BEFORE #test msgid=m0 20");
    }

    /// A server's page BEFORE the oldest shown sits above what is on screen
    /// and below what is cached: the event and the cache entry both say so.
    #[test]
    fn a_server_page_before_is_older_in_the_event_and_the_cache_entry() {
        let mut s = historied("", 50, Book::default()).keeping();
        let (_, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        feed(&mut s, &format!("@label={label} :srv BATCH +h chathistory #test"));
        feed(&mut s, "@batch=h;time=2026-10-22T10:00:05.000Z;msgid=m5 :bob!b@h PRIVMSG #test :five");
        feed(&mut s, ":srv BATCH -h");
        s.kept();
        let (_, label) = asked(&older(&mut s, "#test"));
        feed(&mut s, &format!("@label={label} :srv BATCH +b chathistory #test"));
        feed(&mut s, "@batch=b;time=2026-10-22T10:00:01.000Z;msgid=m1 :bob!b@h PRIVMSG #test :one");
        let out = feed(&mut s, ":srv BATCH -b");
        let olders: Vec<bool> = out.iter().filter_map(|o| if let Output::Event(Event::History { older, .. }) = o { Some(*older) } else { None }).collect();
        assert_eq!(olders, [true]);
        let kept = s.kept();
        let [entry] = kept.as_slice() else { panic!("{kept:?}") };
        assert_eq!(texts(&entry.lines), ["one"]);
        assert!(entry.older, "{entry:?}");
    }

    #[test]
    fn pages_in_one_millisecond_still_walk_back() {
        let mut s = historied("", 2, Book::default());
        let (_, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        let page = |s: &mut Session, label: &str, r: &str, ids: [&str; 2]| {
            feed(s, &format!("@label={label} :srv BATCH +{r} chathistory #test"));
            for id in ids {
                feed(s, &format!("@batch={r};time=2026-10-22T10:00:00.000Z;msgid={id} :bob!b@h PRIVMSG #test :{id}"));
            }
            feed(s, &format!(":srv BATCH -{r}"));
        };
        page(&mut s, &label, "a", ["n2", "n3"]);
        let (wire, label) = asked(&older(&mut s, "#test"));
        assert_eq!(wire, "CHATHISTORY BEFORE #test msgid=n2 2");
        page(&mut s, &label, "b", ["n0", "n1"]);
        // Same time as everything held: still the page before n0, not n2 again.
        assert_eq!(asked(&older(&mut s, "#test")).0, "CHATHISTORY BEFORE #test msgid=n0 2");
        assert_eq!(s.book().newest("#test").and_then(|a| a.msgid.as_deref()), Some("n3"));
    }

    #[test]
    fn one_request_at_a_time_per_target() {
        let mut s = historied("", 50, Book::default());
        feed(&mut s, ":alice!a@h JOIN #test");
        assert!(sent(&older(&mut s, "#TEST")).is_empty());
    }

    #[test]
    fn a_reconnect_fills_the_gap_page_by_page() {
        let mut s = historied("", 2, Book::default());
        feed(&mut s, "@time=2026-10-22T10:00:00.000Z;msgid=m0 :bob!b@h PRIVMSG #test :before the drop");
        let book = s.take_book();
        // The next connection carries the book, and asks only for what is newer.
        let mut s = historied("", 2, book);
        let (wire, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        assert_eq!(wire, "CHATHISTORY AFTER #test msgid=m0 2");
        feed(&mut s, &format!("@label={label} :srv BATCH +h chathistory #test"));
        feed(&mut s, "@batch=h;time=2026-10-22T10:01:00.000Z;msgid=m1 :bob!b@h PRIVMSG #test :gap one");
        feed(&mut s, "@batch=h;time=2026-10-22T10:02:00.000Z;msgid=m2 :bob!b@h PRIVMSG #test :gap two");
        // A live line lands while the gap is filling: the next page still
        // starts where this one ended, not after the live line.
        feed(&mut s, "@time=2026-10-22T11:00:00.000Z;msgid=m9 :bob!b@h PRIVMSG #test :live");
        let out = feed(&mut s, ":srv BATCH -h");
        assert_eq!(texts(&histories(&out)[0].1), ["gap one", "gap two"]);
        // A full page: there may be more.
        let (wire, label) = asked(&out);
        assert_eq!(wire, "CHATHISTORY AFTER #test msgid=m2 2");
        feed(&mut s, &format!("@label={label} :srv BATCH +h2 chathistory #test"));
        feed(&mut s, "@batch=h2;time=2026-10-22T10:03:00.000Z;msgid=m3 :bob!b@h PRIVMSG #test :gap three");
        let out = feed(&mut s, ":srv BATCH -h2");
        assert_eq!(texts(&histories(&out)[0].1), ["gap three"]);
        // A short page: the gap is closed.
        assert!(sent(&out).is_empty(), "{out:?}");
    }

    #[test]
    fn an_empty_page_before_the_oldest_is_the_start() {
        let mut s = historied("", 50, Book::default());
        let (_, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        // A labeled ACK is an empty answer.
        let got = histories(&feed(&mut s, &format!("@label={label} :srv ACK")));
        assert_eq!(got, [(Target::Channel("#test".into()), vec![], true)]);
        // So is an empty batch.
        let (_, label) = asked(&older(&mut s, "#test"));
        feed(&mut s, &format!("@label={label} :srv BATCH +e chathistory #test"));
        assert_eq!(histories(&feed(&mut s, ":srv BATCH -e")), [(Target::Channel("#test".into()), vec![], true)]);
    }

    #[test]
    fn a_msgid_the_server_cannot_find_is_asked_again_by_time_once() {
        let mut book = Book::default();
        book.note("#test", false, &[Line { msgid: Some("gone".into()), time: "2026-10-22T10:00:00Z".parse().unwrap(), ..local_line() }]);
        let mut s = historied("", 50, book);
        let (wire, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        assert_eq!(wire, "CHATHISTORY AFTER #test msgid=gone 20");
        let out = feed(&mut s, &format!("@label={label} :srv FAIL CHATHISTORY MESSAGE_ERROR AFTER #test :Unknown msgid"));
        let (wire, label) = asked(&out);
        assert_eq!(wire, "CHATHISTORY AFTER #test timestamp=2026-10-22T10:00:00.000Z 20");
        let out = feed(&mut s, &format!("@label={label} :srv FAIL CHATHISTORY MESSAGE_ERROR AFTER #test :Still no"));
        // Given up: an empty page (not the start), a note, nothing sent.
        assert_eq!(histories(&out), [(Target::Channel("#test".into()), vec![], false)]);
        assert!(lines(&out).iter().any(|(t, l)| *t == Target::Server && l.text.contains("Still no")), "{out:?}");
        assert!(sent(&out).is_empty());
    }

    #[test]
    fn history_off_asks_for_nothing_and_says_so_at_once() {
        let mut s = Session::new("net", SessionConfig { chathistory: false, ..cfg() });
        s.start();
        feed(&mut s, ":srv CAP * LS :batch labeled-response draft/chathistory");
        feed(&mut s, ":srv CAP alice ACK :batch labeled-response draft/chathistory");
        feed(&mut s, ":srv 001 alice :hi");
        assert!(sent(&feed(&mut s, ":alice!a@h JOIN #test")).is_empty());
        // Nothing more will come, so the window says it is the start.
        assert_eq!(histories(&older(&mut s, "#test")), [(Target::Channel("#test".into()), vec![], true)]);
    }

    #[test]
    fn a_multiline_message_in_history_is_one_line() {
        let mut s = historied("draft/multiline=max-bytes=4096", 1, Book::default());
        let (_, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        feed(&mut s, &format!("@label={label} :srv BATCH +h chathistory #test"));
        feed(&mut s, "@batch=h;time=2026-10-22T10:00:00.000Z;msgid=ml1 :bob!b@h BATCH +ml draft/multiline #test");
        feed(&mut s, "@batch=ml :bob!b@h PRIVMSG #test :first");
        feed(&mut s, "@batch=ml :bob!b@h PRIVMSG #test :second");
        assert!(feed(&mut s, ":srv BATCH -ml").is_empty());
        let got = histories(&feed(&mut s, ":srv BATCH -h"));
        let lines = &got[0].1;
        assert_eq!(texts(lines), ["first\nsecond"]);
        assert_eq!((lines[0].msgid.as_deref(), lines[0].replayed), (Some("ml1"), true));
    }

    #[test]
    fn a_multiline_message_past_the_batch_limit_is_still_history() {
        let mut s = historied("draft/multiline=max-bytes=4096", 50, Book::default());
        let (_, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        feed(&mut s, &format!("@label={label} :srv BATCH +h chathistory #test"));
        for i in 1..crate::batch::MAX_OPEN {
            feed(&mut s, &format!(":srv BATCH +n{i} netsplit a b"));
        }
        // The tracker is full, so this one isn't tracked, but it is still
        // collected, and still part of the page around it.
        feed(&mut s, "@batch=h;time=2026-10-22T10:00:00.000Z;msgid=ml1 :bob!b@h BATCH +ml draft/multiline #test");
        assert_eq!(s.batches.get("ml"), None);
        assert!(feed(&mut s, "@batch=ml :bob!b@h PRIVMSG #test :first").is_empty());
        assert!(feed(&mut s, "@batch=ml :bob!b@h PRIVMSG #test :second").is_empty());
        assert!(feed(&mut s, ":srv BATCH -ml").is_empty());
        let got = histories(&feed(&mut s, ":srv BATCH -h"));
        assert_eq!(texts(&got[0].1), ["first\nsecond"]);
        // A history batch past the limit isn't a page: its lines are shown live.
        feed(&mut s, ":srv BATCH +h2 netsplit a b");
        // A history batch past the limit is still a page: replayed, never news.
        feed(&mut s, ":srv BATCH +h3 chathistory #test");
        assert_eq!(s.batches.get("h3"), None);
        assert!(feed(&mut s, "@batch=h3;time=2026-10-22T09:00:00.000Z;msgid=x :bob!b@h PRIVMSG #test :untracked").is_empty());
        let got = histories(&feed(&mut s, ":srv BATCH -h3"));
        assert_eq!(texts(&got[0].1), ["untracked"]);
        assert!(got[0].1[0].replayed);
    }

    /// A book holding `#test` up to `m0`, at 10:00.
    fn held() -> Book {
        let mut book = Book::default();
        book.note("#test", false, &[Line { msgid: Some("m0".into()), time: "2026-10-22T10:00:00Z".parse().unwrap(), ..local_line() }]);
        book
    }

    /// `ids` as one `chathistory` batch `r` for `#test`, a minute apart
    /// from 10:01, answering `label` (none: unlabeled).
    fn page(s: &mut Session, label: Option<&str>, r: &str, ids: &[&str]) -> Vec<Output> {
        let tag = label.map_or(String::new(), |l| format!("@label={l} "));
        feed(s, &format!("{tag}:srv BATCH +{r} chathistory #test"));
        for (i, id) in ids.iter().enumerate() {
            feed(s, &format!("@batch={r};time=2026-10-22T10:{:02}:00.000Z;msgid={id} :bob!b@h PRIVMSG #test :{id}", i + 1));
        }
        feed(s, &format!(":srv BATCH -{r}"))
    }

    fn newest(s: &Session) -> Option<String> {
        s.book().newest("#test").and_then(|a| a.msgid.clone())
    }

    const OUR_JOIN: &str = "@time=2026-10-22T11:00:00.000Z;msgid=j1 :alice!a@h JOIN #test";

    /// Registered with a query to bob held up to q0, with `line` (from bob)
    /// arriving before the end of the MOTD.
    fn query_line_before_motd(caps: &str, line: &str) -> (Session, Vec<Output>) {
        let mut book = Book::default();
        book.note("bob", true, &[Line { msgid: Some("q0".into()), time: "2026-10-22T10:00:00Z".parse().unwrap(), ..local_line() }]);
        let mut s = Session::new("net", cfg()).with_book(book);
        s.start();
        feed(&mut s, &format!(":srv CAP * LS :{caps}"));
        feed(&mut s, &format!(":srv CAP alice ACK :{caps}"));
        feed(&mut s, ":srv 001 alice :hi");
        feed(&mut s, line);
        let out = feed(&mut s, ":srv 376 alice :End of MOTD");
        (s, out)
    }

    #[test]
    fn a_query_line_before_registration_ends_waits_for_the_gap() {
        let line = "@time=2026-10-22T11:00:00.000Z;msgid=q1 :bob!b@h PRIVMSG alice :early";
        let (_, out) = query_line_before_motd("message-tags server-time batch draft/chathistory", line);
        let wanted: Vec<String> = sent(&out).into_iter().filter(|m| m.starts_with("CHATHISTORY AFTER")).collect();
        assert_eq!(wanted, ["CHATHISTORY AFTER bob msgid=q0 100"]);
        // Without history nothing fills it: the line is held at once.
        let (s, _) = query_line_before_motd("message-tags server-time batch", line);
        assert_eq!(s.book().newest("bob").and_then(|a| a.msgid.as_deref()), Some("q1"));
    }

    fn say_without_echo(s: &mut Session) {
        feed(s, ":srv CAP alice DEL :echo-message");
        s.command(Command::Say { network: "net".into(), target: "#test".into(), text: "hi".into() }, now());
    }

    /// The live line l1, at 11:05, and how the cache is told it meets
    /// what it holds.
    fn l1_kept(s: &mut Session) -> Below {
        feed(s, "@time=2026-10-22T11:05:00.000Z;msgid=l1 :bob!b@h PRIVMSG #test :l1");
        let last = s.kept().pop().expect("l1 kept");
        assert_eq!(last.lines[0].msgid.as_deref(), Some("l1"));
        last.below
    }

    #[test]
    fn a_hole_while_the_gap_fills_is_not_filled_in_by_the_page() {
        let mut s = historied("", 2, held()).keeping();
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        say_without_echo(&mut s);
        page(&mut s, Some(&label), "a", &["m1"]);
        assert_eq!(l1_kept(&mut s), Below::Breaks);
    }

    /// bob's m2 at 10:02, live.
    fn m2_live(s: &mut Session) {
        let out = feed(s, "@time=2026-10-22T10:02:00.000Z;msgid=m2 :bob!b@h PRIVMSG #test :m2");
        assert_eq!(lines(&out).len(), 1, "{out:?}");
    }

    #[test]
    fn a_line_shown_live_while_the_page_is_on_its_way_is_not_shown_again() {
        // The server answers our JOIN's request after bob's line came live,
        // and holds it by then: the page brings it again, same msgid.
        for book in [Book::default(), held()] {
            let mut s = historied("", 20, book);
            let (_, label) = asked(&feed(&mut s, OUR_JOIN));
            m2_live(&mut s);
            let got = histories(&page(&mut s, Some(&label), "a", &["m1", "m2"]));
            let [(_, l, _)] = got.as_slice() else { panic!("{got:?}") };
            assert_eq!(texts(l), ["m1"]);
        }
    }

    #[test]
    fn a_page_of_lines_all_shown_live_comes_empty_but_says_what_was_sent() {
        let mut s = historied("", 20, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        m2_live(&mut s);
        let out = page(&mut s, Some(&label), "a", &["m2"]);
        let sent: Vec<(usize, usize)> = out
            .iter()
            .filter_map(|o| match o {
                Output::Event(Event::History { lines, sent, .. }) => Some((lines.len(), *sent)),
                _ => None,
            })
            .collect();
        assert_eq!(sent, [(0, 1)], "{out:?}");
    }

    #[test]
    fn a_line_shown_live_before_a_drop_is_not_shown_again_by_the_next_connection() {
        // The drop came before the page did: the next connection asks for
        // the same gap, and its page holds the line seen live.
        let mut s = historied("", 20, Book::default());
        asked(&feed(&mut s, OUR_JOIN));
        m2_live(&mut s);
        let mut s = historied("", 20, s.take_book());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        let got = histories(&page(&mut s, Some(&label), "b", &["m1", "m2"]));
        let [(_, l, _)] = got.as_slice() else { panic!("{got:?}") };
        assert_eq!(texts(l), ["m1"]);
    }

    #[test]
    fn a_hole_while_the_latest_page_comes_is_not_filled_in_by_it() {
        let mut s = historied("", 2, Book::default()).keeping();
        let (_, label) = asked(&older(&mut s, "#test"));
        say_without_echo(&mut s);
        page(&mut s, Some(&label), "a", &["m1"]);
        assert_eq!(l1_kept(&mut s), Below::Breaks);
        // Without the hole, the page is the live end.
        let mut s = historied("", 2, Book::default()).keeping();
        let (_, label) = asked(&older(&mut s, "#test"));
        page(&mut s, Some(&label), "a", &["m1"]);
        assert_eq!(l1_kept(&mut s), Below::Joins("m1".into()));
    }

    #[test]
    fn a_page_past_its_cap_is_kept_as_cut_off() {
        // The latest page, three items for a limit of two: what was dropped
        // is next to the live end.
        let mut s = historied("", 2, Book::default()).keeping();
        let (_, label) = asked(&older(&mut s, "#test"));
        page(&mut s, Some(&label), "a", &["m1", "m2", "m3"]);
        assert_eq!(l1_kept(&mut s), Below::Breaks);
        // A page after, past its cap: it can't be said to join either.
        let mut s = historied("", 2, held()).keeping();
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        s.kept();
        page(&mut s, Some(&label), "a", &["m1", "m2", "m3"]);
        let runs: Vec<(Below, Above)> = s.kept().into_iter().map(|e| (e.below, e.above)).collect();
        assert_eq!(runs, [(Below::Breaks, Above::Breaks)]);
    }

    #[test]
    fn cached_lines_are_a_page_the_book_learns() {
        let mut s = Session::new("net", cfg());
        let line = Line { msgid: Some("c1".into()), replayed: true, ..local_line() };
        let out = s.cached("#test", vec![line.clone()]);
        assert_eq!(histories(&out), [(Target::Channel("#test".into()), vec![line], false)]);
        assert_eq!(s.book().oldest("#test").and_then(|a| a.msgid.as_deref()), Some("c1"));
    }

    #[test]
    fn cached_lines_move_only_the_oldest_and_leave_requests_alone() {
        let mut s = historied("", 2, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        // Stored before m0 in the same second: still older, so it is the oldest now.
        let tied = Line { msgid: Some("c0".into()), time: "2026-10-22T10:00:00Z".parse().unwrap(), replayed: true, ..local_line() };
        let out = s.cached("#test", vec![tied]);
        assert!(sent(&out).is_empty(), "{out:?}");
        assert_eq!(s.book().oldest("#test").and_then(|a| a.msgid.as_deref()), Some("c0"));
        assert_eq!(newest(&s).as_deref(), Some("m0"));
        // The gap's request is still the one out: its short page closes the
        // gap, and our join (live meanwhile) is the newest.
        page(&mut s, Some(&label), "a", &["m1"]);
        assert_eq!(newest(&s).as_deref(), Some("j1"));
        assert_eq!(asked(&older(&mut s, "#test")).0, "CHATHISTORY BEFORE #test msgid=c0 2");
    }

    #[test]
    fn a_gap_cut_off_mid_fill_is_asked_for_again() {
        let mut s = historied("", 2, held());
        let (wire, label) = asked(&feed(&mut s, OUR_JOIN));
        assert_eq!(wire, "CHATHISTORY AFTER #test msgid=m0 2");
        // A live line while the gap fills doesn't close it either.
        feed(&mut s, "@time=2026-10-22T11:01:00.000Z;msgid=live :bob!b@h PRIVMSG #test :live");
        assert_eq!(asked(&page(&mut s, Some(&label), "a", &["m1", "m2"])).0, "CHATHISTORY AFTER #test msgid=m2 2");
        // The drop: our join and the live line are past what is filled.
        s.end(now());
        let mut s = historied("", 2, s.take_book());
        assert_eq!(asked(&feed(&mut s, OUR_JOIN)).0, "CHATHISTORY AFTER #test msgid=m2 2");
    }

    #[test]
    fn a_gap_that_fails_stays_open_and_one_that_fills_takes_the_live_lines() {
        let mut s = historied("", 2, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        let (_, label) = asked(&feed(&mut s, &format!("@label={label} :srv FAIL CHATHISTORY MESSAGE_ERROR AFTER #test :no")));
        feed(&mut s, &format!("@label={label} :srv FAIL CHATHISTORY MESSAGE_ERROR AFTER #test :no"));
        assert_eq!(newest(&s).as_deref(), Some("m0"));
        // Filled: a short page closes the gap, and our join is the newest.
        let mut s = historied("", 2, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        assert!(sent(&page(&mut s, Some(&label), "a", &["m1"])).is_empty());
        assert_eq!(newest(&s).as_deref(), Some("j1"));
        // So is an empty answer.
        let mut s = historied("", 2, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        feed(&mut s, &format!("@label={label} :srv ACK"));
        assert_eq!(newest(&s).as_deref(), Some("j1"));
    }

    #[test]
    fn pages_without_our_label_answer_nothing() {
        let mut s = historied("", 5, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        // A bouncer's replay, and an answer to someone else's label: shown, but no answer.
        for (r, l) in [("u", None), ("f", Some("theirs"))] {
            let out = page(&mut s, l, r, &["x1", "x2", "x3", "x4", "x5"]);
            assert_eq!(texts(&histories(&out)[0].1), ["x1", "x2", "x3", "x4", "x5"]);
            assert!(sent(&out).is_empty(), "{out:?}");
            assert_eq!(newest(&s).as_deref(), Some("m0"));
        }
        // Ours still finds its request.
        let out = page(&mut s, Some(&label), "a", &["m1"]);
        assert_eq!(histories(&out)[0].0, Target::Channel("#test".into()));
        assert_eq!(newest(&s).as_deref(), Some("j1"));
    }

    #[test]
    fn a_page_nobody_asked_for_widens_only_what_it_touches() {
        let mut s = historied("", 5, Book::default());
        // Nothing held: it is what we hold.
        page(&mut s, None, "u", &["u1", "u2"]);
        assert_eq!(newest(&s).as_deref(), Some("u2"));
        // Starting past the newest: there may be a gap between, so no.
        feed(&mut s, "@batch=z :srv BATCH +z chathistory #test");
        feed(&mut s, "@batch=z;time=2026-10-22T10:30:00.000Z;msgid=far :bob!b@h PRIVMSG #test :far");
        feed(&mut s, ":srv BATCH -z");
        assert_eq!(newest(&s).as_deref(), Some("u2"));
        // Overlapping what is held: yes.
        page(&mut s, None, "o", &["u1", "u2", "u3"]);
        assert_eq!(newest(&s).as_deref(), Some("u3"));
    }

    #[test]
    fn a_page_that_ends_where_it_was_asked_from_is_not_followed() {
        let mut s = historied("", 1, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        feed(&mut s, &format!("@label={label} :srv BATCH +a chathistory #test"));
        feed(&mut s, "@batch=a;time=2026-10-22T10:00:00.000Z;msgid=m0 :bob!b@h PRIVMSG #test :m0");
        assert!(sent(&feed(&mut s, ":srv BATCH -a")).is_empty());
    }

    #[test]
    fn history_needs_server_time() {
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, ":srv CAP * LS :batch draft/chathistory");
        feed(&mut s, ":srv CAP alice ACK :batch draft/chathistory");
        feed(&mut s, ":srv 001 alice :hi");
        assert!(sent(&feed(&mut s, ":alice!a@h JOIN #test")).is_empty());
    }

    #[test]
    fn older_after_giving_up_asks_nothing() {
        let mut s = historied("", 5, held());
        let (_, label) = asked(&older(&mut s, "#test"));
        let (_, label) = asked(&feed(&mut s, &format!("@label={label} :srv FAIL CHATHISTORY MESSAGE_ERROR BEFORE #test :no")));
        feed(&mut s, &format!("@label={label} :srv FAIL CHATHISTORY MESSAGE_ERROR BEFORE #test :no"));
        for _ in 0..3 {
            let out = older(&mut s, "#test");
            assert!(sent(&out).is_empty());
            assert_eq!(histories(&out), [(Target::Channel("#test".into()), vec![], false)]);
            assert!(lines(&out).is_empty(), "no note again: {out:?}");
        }
        // A new connection tries again.
        s.start();
        assert!(s.inflight.is_empty() && s.gave_up.is_empty());
    }

    /// A query window on screen that fits asks `Older` as soon as the UI
    /// hears 001. It waits for the end of registration and the gap fill:
    /// the PMs that came while away still arrive, and the page before is
    /// held to the server's limit.
    #[test]
    fn older_at_001_waits_for_the_gap_fill() {
        let mut book = Book::default();
        book.note("bob", true, &[Line { msgid: Some("q0".into()), time: "2026-10-22T10:00:00Z".parse().unwrap(), ..local_line() }]);
        let mut s = Session::new("net", SessionConfig { history_page: Some(20), ..cfg() }).with_book(book);
        s.start();
        let caps = "message-tags server-time batch labeled-response draft/chathistory";
        feed(&mut s, &format!(":srv CAP * LS :{caps}"));
        feed(&mut s, &format!(":srv CAP alice ACK :{caps}"));
        feed(&mut s, ":srv 001 alice :hi");
        assert!(sent(&older(&mut s, "bob")).is_empty(), "nothing before the gap fill");
        feed(&mut s, ":srv 005 alice CHANTYPES=# CHATHISTORY=5 :are supported");
        let out = feed(&mut s, ":srv 376 alice :End of MOTD");
        let asks: Vec<String> = sent(&out).into_iter().filter(|m| m.contains("CHATHISTORY") && !m.contains("TARGETS")).collect();
        assert_eq!(asks.len(), 1, "{asks:?}");
        assert!(asks[0].ends_with("CHATHISTORY AFTER bob msgid=q0 5"), "{asks:?}");
        let label = out
            .iter()
            .find_map(|o| match o {
                Output::Send(m) if m.params.first().map(String::as_str) == Some("AFTER") => m.tag("label").map(str::to_owned),
                _ => None,
            })
            .unwrap();
        feed(&mut s, &format!("@label={label} :srv BATCH +a chathistory bob"));
        feed(&mut s, "@batch=a;time=2026-10-22T10:30:00.000Z;msgid=q1 :bob!b@h PRIVMSG alice :while you were away");
        let out = feed(&mut s, ":srv BATCH -a");
        let got = histories(&out);
        assert_eq!(texts(&got[0].1), ["while you were away"]);
        // Then the page before, at the server's limit.
        assert_eq!(asked(&out).0, "CHATHISTORY BEFORE bob msgid=q0 5");
        assert_eq!(s.book().newest("bob").and_then(|a| a.msgid.as_deref()), Some("q1"));
    }

    /// A gap fill asked while a page before is out is sent once that one
    /// is in, never dropped, and opens its gap only when it goes.
    #[test]
    fn a_request_that_meets_one_in_flight_goes_after_it() {
        let mut s = historied("", 3, held());
        let (wire, label) = asked(&older(&mut s, "#test"));
        assert_eq!(wire, "CHATHISTORY BEFORE #test msgid=m0 3");
        assert!(sent(&feed(&mut s, OUR_JOIN)).is_empty());
        assert!(!s.gaps.contains_key("#test"), "no gap while it waits");
        let out = page(&mut s, Some(&label), "b", &[]);
        assert_eq!(asked(&out).0, "CHATHISTORY AFTER #test msgid=m0 3");
        assert!(s.gaps.contains_key("#test"));
    }

    fn filled(out: &[Output]) -> Vec<Target> {
        out.iter()
            .filter_map(|o| match o {
                Output::Event(Event::Filled { target, .. }) => Some(target.clone()),
                _ => None,
            })
            .collect()
    }

    /// The UI moves no read marker until a window's history is in: the
    /// session says when, after the page.
    #[test]
    fn a_window_is_filled_once_its_latest_page_or_gap_fill_is_in() {
        let chan = || Target::Channel("#test".into());
        let mut s = historied("", 3, Book::default());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        let out = page(&mut s, Some(&label), "l", &["m1"]);
        assert_eq!(filled(&out), [chan()]);
        let at = out.iter().position(|o| matches!(o, Output::Event(Event::Filled { .. }))).unwrap();
        assert!(out[..at].iter().any(|o| matches!(o, Output::Event(Event::History { .. }))), "after the page: {out:?}");
        // A gap fill: only its last page.
        let mut s = historied("", 2, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        let out = page(&mut s, Some(&label), "a", &["m1", "m2"]);
        assert!(filled(&out).is_empty(), "more to come: {out:?}");
        let (_, label) = asked(&out);
        assert_eq!(filled(&feed(&mut s, &format!("@label={label} :srv ACK"))), [chan()]);
        // No history: at once.
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, ":srv CAP * LS :batch");
        feed(&mut s, ":srv CAP alice ACK :batch");
        feed(&mut s, ":srv 001 alice :hi");
        assert_eq!(filled(&feed(&mut s, ":alice!a@h JOIN #test")), [chan()]);
    }

    #[test]
    fn older_while_a_request_is_out_waits_for_it() {
        let mut s = historied("", 2, Book::default());
        let (_, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        assert!(sent(&older(&mut s, "#test")).is_empty());
        let out = page(&mut s, Some(&label), "a", &["m1", "m2"]);
        assert_eq!(texts(&histories(&out)[0].1), ["m1", "m2"]);
        assert_eq!(asked(&out).0, "CHATHISTORY BEFORE #test msgid=m1 2");
    }

    #[test]
    fn a_page_is_bounded() {
        let mut s = historied("", 2, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        let out = page(&mut s, Some(&label), "a", &["m1", "m2", "m3", "m4", "m5"]);
        assert_eq!(texts(&histories(&out)[0].1), ["m1", "m2"]);
        // Full, so the next page starts after the last one kept.
        assert_eq!(asked(&out).0, "CHATHISTORY AFTER #test msgid=m2 2");
        // One nobody asked for is held to the page size.
        let out = page(&mut s, None, "u", &["x1", "x2", "x3"]);
        assert_eq!(texts(&histories(&out)[0].1), ["x1", "x2"]);
    }

    #[test]
    fn without_labels_a_page_answers_its_targets_request() {
        let mut s = Session::new("net", SessionConfig { history_page: Some(20), ..cfg() });
        s.start();
        feed(&mut s, ":srv CAP * LS :server-time batch draft/chathistory");
        feed(&mut s, ":srv CAP alice ACK :server-time batch draft/chathistory");
        feed(&mut s, ":srv 001 alice :hi");
        // The end of the MOTD asks TARGETS; answered, it is out of the way.
        feed(&mut s, ":srv 376 alice :End of MOTD");
        feed(&mut s, ":srv BATCH +t draft/chathistory-targets");
        feed(&mut s, ":srv BATCH -t");
        let out = feed(&mut s, ":alice!a@h JOIN #test");
        assert_eq!(sent(&out), ["CHATHISTORY LATEST #test * 20"]);
        feed(&mut s, ":srv BATCH +e chathistory #test");
        assert_eq!(histories(&feed(&mut s, ":srv BATCH -e")), [(Target::Channel("#test".into()), vec![], true)]);
        assert!(s.inflight.is_empty());
    }

    #[test]
    fn an_unlabeled_fail_is_matched_by_its_target() {
        let mut s = historied("", 5, Book::default());
        asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        let out = feed(&mut s, ":srv FAIL CHATHISTORY INVALID_TARGET LATEST #TEST :nope");
        assert_eq!(histories(&out), [(Target::Channel("#test".into()), vec![], false)]);
        assert!(lines(&out).iter().any(|(t, l)| *t == Target::Server && l.text.contains("nope")));
        assert!(s.inflight.is_empty());
    }

    #[test]
    fn a_page_cut_off_by_the_drop_is_shown_and_kept() {
        let mut s = historied("", 5, held());
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        feed(&mut s, &format!("@label={label} :srv BATCH +a chathistory #test"));
        feed(&mut s, "@batch=a;time=2026-10-22T10:01:00.000Z;msgid=m1 :bob!b@h PRIVMSG #test :m1");
        let got = histories(&s.end(now()));
        assert_eq!(got.len(), 1);
        assert_eq!((texts(&got[0].1), got[0].2), (vec!["m1"], false));
        // What came is held, and no further.
        assert_eq!(newest(&s).as_deref(), Some("m1"));
    }

    #[test]
    fn a_history_batch_nobody_asked_for_is_still_history() {
        let mut s = historied("", 50, Book::default());
        feed(&mut s, ":srv BATCH +z chathistory #other");
        feed(&mut s, "@batch=z;time=2026-10-22T10:00:00.000Z;msgid=z1 :bob!b@h PRIVMSG #other :replayed on join");
        let got = histories(&feed(&mut s, ":srv BATCH -z"));
        assert_eq!(got.len(), 1);
        assert_eq!(texts(&got[0].1), ["replayed on join"]);
    }

    #[test]
    fn open_queries_are_backfilled_once_registered() {
        let mut book = Book::default();
        book.open("bob", true);
        let mut s = Session::new("net", cfg()).with_book(book);
        s.start();
        feed(&mut s, ":srv CAP * LS :server-time batch draft/chathistory");
        feed(&mut s, ":srv CAP alice ACK :server-time batch draft/chathistory");
        feed(&mut s, ":srv 001 alice :hi");
        feed(&mut s, ":srv 005 alice CHANTYPES=# CHATHISTORY=50 :are supported");
        let out = feed(&mut s, ":srv 376 alice :End of MOTD");
        let latest: Vec<String> = sent(&out).into_iter().filter(|l| l.contains("LATEST")).collect();
        assert_eq!(latest, ["CHATHISTORY LATEST bob * 50"]);
        // A query opened later is asked for at once.
        let out = s.command(Command::Open { network: "net".into(), target: "carol".into() }, now());
        assert_eq!(sent(&out), ["CHATHISTORY LATEST carol * 50"]);
        assert!(s.book().get("carol").is_some_and(|k| k.query));
    }

    /// A line to build on in tests.
    pub(crate) fn local_line() -> Line {
        Line {
            raw: None,
            seq: 0,
            time: now(),
            msgid: None,
            kind: LineKind::Privmsg,
            nick: Some("bob".into()),
            text: String::new(),
            own: false,
            delivery: Delivery::Sent,
            boundary: false,
            replayed: false,
            via: None,
            reply_to: None,
        }
    }

    /// What ZNC with its playback module offers: no chathistory.
    const ZNC: &str = "batch server-time message-tags znc.in/playback znc.in/self-message";

    /// Registered through ZNC with `caps` (all ACKed), `book` carried in,
    /// with the clock at `at`. Gives back what the end of the MOTD sent
    /// (the PLAY).
    fn zncd_at(caps: &str, book: Book, at: DateTime<Utc>) -> (Session, Vec<Output>) {
        let mut s = Session::new("net", cfg()).with_book(book);
        s.start();
        for l in [
            format!(":irc.znc.in CAP * LS :{caps}"),
            format!(":irc.znc.in CAP alice ACK :{caps}"),
            ":irc.znc.in 001 alice :Welcome".to_owned(),
            ":irc.znc.in 005 alice CHANTYPES=# :are supported".to_owned(),
        ] {
            s.handle(Message::parse(&l).unwrap(), at);
        }
        let out = s.handle(Message::parse(":irc.znc.in 376 alice :End of MOTD").unwrap(), at);
        (s, out)
    }

    /// Registered through ZNC with `caps` (all ACKed), `book` carried in.
    /// Gives back what the end of the MOTD sent (the PLAY).
    pub(crate) fn zncd_with(caps: &str, book: Book) -> (Session, Vec<Output>) {
        zncd_at(caps, book, now())
    }

    pub(crate) fn zncd(book: Book) -> (Session, Vec<Output>) {
        zncd_with(ZNC, book)
    }

    /// ZNC's PONG after our PLAY: its replay is all in.
    pub(crate) fn played(s: &mut Session) -> Vec<Output> {
        feed(s, &format!(":irc.znc.in PONG irc.znc.in :{}", playback::DONE))
    }

    /// A recorded transcript's server lines (`> ` marks what the client sent).
    fn recorded(text: &str) -> impl Iterator<Item = &str> {
        text.lines().filter(|l| !l.is_empty() && !l.starts_with("> "))
    }

    fn plays(out: &[Output]) -> Vec<String> {
        sent(out).into_iter().filter(|m| m.starts_with("PRIVMSG *playback")).collect()
    }

    /// When the recordings were made: just after their last replayed line.
    fn recorded_at() -> DateTime<Utc> {
        "2026-11-02T02:28:03.220Z".parse().unwrap()
    }

    #[test]
    fn znc_is_asked_for_everything_after_the_newest_line_held() {
        let (_, out) = zncd(Book::default());
        assert_eq!(plays(&out), ["PRIVMSG *playback :PLAY * 0"]);
        // held(): #test up to 2026-10-22T10:00:00Z.
        let (_, out) = zncd(held());
        assert_eq!(plays(&out), ["PRIVMSG *playback :PLAY * 1792663200"]);
    }

    /// The PLAY the next connection sends, after this one drops.
    fn next_play(s: &mut Session) -> Vec<String> {
        s.end(now());
        plays(&zncd(s.take_book()).1)
    }

    #[test]
    fn a_play_cut_off_before_its_answer_is_asked_again_from_the_same_second() {
        // held(): #test up to 10:00:00. Our JOIN comes live at 10:05 while
        // the PLAY is out, then the connection drops before ZNC answers:
        // the next PLAY must still ask from 10:00, or what came between is
        // never replayed.
        let (mut s, out) = zncd(held());
        let live = feed(&mut s, "@time=2026-10-22T10:05:00.000Z :alice!a@h JOIN #test");
        assert_eq!(lines(&live).len(), 1, "{live:?}");
        assert_eq!(next_play(&mut s), ["PRIVMSG *playback :PLAY * 1792663200"]);
        // Answered in full (ZNC's PONG follows its replay), the live line
        // is held, and the next PLAY starts at its second.
        let (mut s, _) = zncd(held());
        feed(&mut s, "@time=2026-10-22T10:05:00.000Z :alice!a@h JOIN #test");
        played(&mut s);
        assert_eq!(next_play(&mut s), ["PRIVMSG *playback :PLAY * 1792663500"]);
        // A live line after the answer moves it on at once.
        let (mut s, _) = zncd(held());
        played(&mut s);
        feed(&mut s, "@time=2026-10-22T10:06:00.000Z :bob!b@h PRIVMSG #test :hi");
        assert_eq!(next_play(&mut s), ["PRIVMSG *playback :PLAY * 1792663560"]);
        // The PING that marks the end of the replay goes right after PLAY.
        let asked: Vec<String> = sent(&out).into_iter().filter(|m| m.starts_with("PRIVMSG *playback") || m.starts_with("PING")).collect();
        assert_eq!(asked, ["PRIVMSG *playback :PLAY * 1792663200".to_owned(), format!("PING {}", playback::DONE)]);
    }

    #[test]
    fn a_replayed_buffer_moves_the_next_play_only_once_the_replay_is_done() {
        // One buffer's whole batch is in, but the PONG never came: another
        // buffer's batch may still have been on its way.
        let (mut s, _) = zncd(held());
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:05:00.000Z :bob!b@h PRIVMSG #test :away");
        let got = histories(&feed(&mut s, ":znc.in BATCH -p"));
        assert_eq!(got.iter().flat_map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), ["away"], "still shown at once");
        assert_eq!(next_play(&mut s), ["PRIVMSG *playback :PLAY * 1792663200"]);
        // Cut off inside a batch, or without batches: the same.
        let (mut s, _) = zncd(held());
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:05:00.000Z :bob!b@h PRIVMSG #test :away");
        assert_eq!(next_play(&mut s), ["PRIVMSG *playback :PLAY * 1792663200"]);
        let (mut s, _) = zncd_with("server-time znc.in/playback", held());
        let out = feed(&mut s, "@time=2026-10-22T10:05:00.000Z :bob!b@h PRIVMSG #test :away");
        assert_eq!(histories(&out).len(), 1, "{out:?}");
        assert_eq!(next_play(&mut s), ["PRIVMSG *playback :PLAY * 1792663200"]);
        // With the PONG, the replay's newest is held.
        let (mut s, _) = zncd(held());
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:05:00.000Z :bob!b@h PRIVMSG #test :away");
        feed(&mut s, ":znc.in BATCH -p");
        played(&mut s);
        assert_eq!(next_play(&mut s), ["PRIVMSG *playback :PLAY * 1792663500"]);
    }

    #[test]
    fn a_drop_between_two_buffers_replays_loses_neither() {
        // Away: bob wrote to us at 10:03, #test spoke at 10:05. ZNC replays
        // #test first; the drop comes before bob's batch is read.
        let (mut s, _) = zncd(held());
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:05:00.000Z :bob!b@h PRIVMSG #test :in the channel");
        feed(&mut s, ":znc.in BATCH -p");
        // The next PLAY still reaches back past 10:03, and ZNC sends both.
        let (mut s, out) = {
            s.end(now());
            zncd(s.take_book())
        };
        assert_eq!(plays(&out), ["PRIVMSG *playback :PLAY * 1792663200"]);
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:05:00.000Z :bob!b@h PRIVMSG #test :in the channel");
        let chan = histories(&feed(&mut s, ":znc.in BATCH -p"));
        feed(&mut s, ":znc.in BATCH +q znc.in/playback bob");
        feed(&mut s, "@batch=q;time=2026-10-22T10:03:00.000Z :bob!b@h PRIVMSG alice :psst");
        let query = histories(&feed(&mut s, ":znc.in BATCH -q"));
        played(&mut s);
        assert_eq!(chan.iter().flat_map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), ["in the channel"]);
        assert_eq!(query.iter().flat_map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), ["psst"]);
        // Both held now: the next PLAY is from the newest of them.
        assert_eq!(next_play(&mut s), ["PRIVMSG *playback :PLAY * 1792663500"]);
    }

    #[test]
    fn a_stray_pong_with_our_token_means_nothing_without_a_play() {
        // History off: no PLAY. A `/quote PING hirc-played` comes back.
        let mut s = Session::new("net", SessionConfig { chathistory: false, ..cfg() });
        s.start();
        for l in [format!(":irc.znc.in CAP * LS :{ZNC}"), format!(":irc.znc.in CAP alice ACK :{ZNC}"), ":irc.znc.in 001 alice :Welcome".to_owned()] {
            feed(&mut s, &l);
        }
        feed(&mut s, ":irc.znc.in 376 alice :End of MOTD");
        assert!(s.playing.is_none());
        let out = played(&mut s);
        assert!(out.is_empty(), "{out:?}");
        assert!(s.playing.is_none());
    }

    #[test]
    fn znc_answers_the_ping_after_its_whole_replay() {
        // Recorded with the harness's own token; ZNC answers any PING
        // itself, after the batches of the PLAY before it.
        let play = include_str!("../tests/data/znc-1.10.3-play-batch.txt").replace("hirc-done", playback::DONE);
        let (mut s, _) = zncd_at(ZNC, Book::default(), recorded_at());
        let mut lines: Vec<&str> = recorded(&play).collect();
        let pong = lines.pop().unwrap();
        assert!(pong.contains(" PONG "), "{pong}");
        for l in lines {
            s.handle(Message::parse(l).unwrap(), recorded_at());
        }
        assert!(s.playing.is_some(), "still waiting for the PONG");
        s.handle(Message::parse(pong).unwrap(), recorded_at());
        assert!(s.playing.is_none());
    }

    #[test]
    fn chathistory_wins_over_playback_and_the_config_can_say_no() {
        let (_, out) = zncd_with(&format!("{ZNC} draft/chathistory"), Book::default());
        assert!(plays(&out).is_empty(), "{out:?}");
        assert!(sent(&out).iter().any(|m| m.starts_with("CHATHISTORY TARGETS")), "{out:?}");
        // Without the cap, nothing to ask.
        let (_, out) = zncd_with("batch server-time", Book::default());
        assert!(plays(&out).is_empty(), "{out:?}");
        // History turned off for this server.
        let mut s = Session::new("net", SessionConfig { chathistory: false, ..cfg() });
        s.start();
        feed(&mut s, &format!(":irc.znc.in CAP * LS :{ZNC}"));
        feed(&mut s, &format!(":irc.znc.in CAP alice ACK :{ZNC}"));
        feed(&mut s, ":irc.znc.in 001 alice :Welcome");
        assert!(plays(&feed(&mut s, ":irc.znc.in 376 alice :End of MOTD")).is_empty());
    }

    #[test]
    fn a_playback_batch_is_one_page_of_history() {
        let (mut s, _) = zncd(Book::default());
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        for t in ["one", "two"] {
            let out = feed(&mut s, &format!("@batch=p;time=2026-10-22T10:01:00.000Z :bob!b@h PRIVMSG #test :{t}"));
            assert!(lines(&out).is_empty(), "history is not news: {out:?}");
        }
        let got = histories(&feed(&mut s, ":znc.in BATCH -p"));
        let [(target, l, start)] = got.as_slice() else { panic!("{got:?}") };
        assert_eq!((target, *start), (&Target::Channel("#test".into()), false));
        assert_eq!(texts(l), ["one", "two"]);
        assert!(l.iter().all(|l| l.replayed));
    }

    #[test]
    fn a_line_shown_live_before_znc_answers_the_play_is_not_shown_again() {
        // ZNC buffers bob's line before it gets to our PLAY: the replay
        // brings it again, and its made-up msgid is the live copy's.
        let (mut s, _) = zncd(Book::default());
        let live = feed(&mut s, "@time=2026-10-22T12:00:01.500Z :bob!b@h PRIVMSG #test :before");
        assert_eq!(lines(&live).len(), 1, "{live:?}");
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T11:00:00.000Z :bob!b@h PRIVMSG #test :old");
        feed(&mut s, "@batch=p;time=2026-10-22T12:00:01.500Z :bob!b@h PRIVMSG #test :before");
        // The same words in another millisecond are another line.
        feed(&mut s, "@batch=p;time=2026-10-22T12:00:01.530Z :bob!b@h PRIVMSG #test :before");
        let got = histories(&feed(&mut s, ":znc.in BATCH -p"));
        let [(_, l, _)] = got.as_slice() else { panic!("{got:?}") };
        assert_eq!(texts(l), ["old", "before"]);
        assert_eq!(l[1].time, "2026-10-22T12:00:01.530Z".parse::<DateTime<Utc>>().unwrap());
    }

    #[test]
    fn a_query_replay_opens_its_window_with_both_sides() {
        let (mut s, _) = zncd(Book::default());
        feed(&mut s, ":znc.in BATCH +q znc.in/playback bob");
        feed(&mut s, "@batch=q;time=2026-10-22T10:01:00.000Z :bob!b@h PRIVMSG alice :psst");
        feed(&mut s, "@batch=q;time=2026-10-22T10:02:00.000Z :alice!a@znc.in PRIVMSG bob :hey");
        let got = histories(&feed(&mut s, ":znc.in BATCH -q"));
        let [(target, l, _)] = got.as_slice() else { panic!("{got:?}") };
        assert_eq!(*target, Target::Query("bob".into()));
        assert_eq!(texts(l), ["psst", "hey"]);
        assert_eq!(l.iter().map(|l| l.own).collect::<Vec<_>>(), [false, true]);
    }

    #[test]
    fn without_batches_a_line_timed_at_or_before_the_play_is_history() {
        let (mut s, out) = zncd_with("server-time znc.in/playback", held());
        assert_eq!(plays(&out), ["PRIVMSG *playback :PLAY * 1792663200"]);
        // Anything from before we asked is ZNC's replay, whichever buffer
        // it is from and in whatever order it comes.
        for at in ["2026-10-22T10:30:00.000Z", "2026-10-22T12:00:00.000Z", "2026-10-22T10:00:00.000Z"] {
            let out = feed(&mut s, &format!("@time={at} :bob!b@h PRIVMSG #test :old"));
            assert!(lines(&out).is_empty(), "{out:?}");
            assert_eq!(histories(&out).iter().flat_map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), ["old"]);
            assert!(histories(&out)[0].1[0].replayed);
        }
        let out = feed(&mut s, "@time=2026-10-22T12:00:01.000Z :bob!b@h PRIVMSG #test :new");
        assert_eq!(lines(&out).len(), 1, "{out:?}");
        assert!(histories(&out).is_empty(), "{out:?}");
    }

    #[test]
    fn with_batches_only_the_batch_is_history() {
        // The batch holds the whole replay: a loose line timed in the past
        // (a clock ahead of the server's) is still news.
        let (mut s, _) = zncd(held());
        let out = feed(&mut s, "@time=2026-10-22T11:00:00.000Z :bob!b@h PRIVMSG #test :live");
        assert_eq!(lines(&out).len(), 1, "{out:?}");
    }

    #[test]
    fn before_any_play_old_times_are_not_history() {
        // History off: no PLAY, so no line is taken for its replay.
        let (mut s, _) = zncd_with("server-time", Book::default());
        let out = feed(&mut s, "@time=2026-10-22T10:00:00.000Z :bob!b@h PRIVMSG #test :old but live");
        assert_eq!(lines(&out).len(), 1, "{out:?}");
    }

    /// No event at all in `out`: no line, no history, no window.
    fn silent(out: &[Output]) -> bool {
        out.iter().all(|o| !matches!(o, Output::Event(_)))
    }

    #[test]
    fn our_play_echoed_back_shows_nothing() {
        // The `*playback` query held open, so only the echo guard keeps
        // the echo out (not the rule for services nobody opened).
        let mut book = Book::default();
        book.open("*playback", true);
        let (mut s, _) = zncd_with(&format!("{ZNC} echo-message"), book.clone());
        let out = feed(&mut s, "@time=2026-10-22T12:00:00.000Z :alice!~alice@127.0.0.1 PRIVMSG *playback :PLAY * 0");
        assert!(silent(&out), "{out:?}");
        // Without batches the echo is timed before the cut, and still shows nothing.
        let (mut s, _) = zncd_with("server-time echo-message znc.in/playback", book);
        let out = feed(&mut s, "@time=2026-10-22T11:59:59.000Z :alice!~alice@127.0.0.1 PRIVMSG *playback :PLAY * 0");
        assert!(silent(&out), "{out:?}");
    }

    #[test]
    fn our_play_echoed_back_altered_still_shows_nothing() {
        let mut book = Book::default();
        book.open("*playback", true);
        let (mut s, _) = zncd_with(&format!("{ZNC} echo-message"), book);
        for echo in ["PRIVMSG *playback :PLAY * 0 ", "PRIVMSG *Playback :play * 0", "PRIVMSG *playback :PLAY * 0.000", "NOTICE *playback :PLAY #test 0"] {
            let out = feed(&mut s, &format!("@time=2026-10-22T12:00:00.000Z :alice!~alice@127.0.0.1 {echo}"));
            assert!(silent(&out), "{echo}: {out:?}");
        }
        // With no PLAY out (history off), the user's own `PLAY` to an open
        // `*playback` is an ordinary line.
        let mut book = Book::default();
        book.open("*playback", true);
        let mut s = Session::new("net", SessionConfig { chathistory: false, ..cfg() }).with_book(book);
        s.start();
        feed(&mut s, &format!(":irc.znc.in CAP * LS :{ZNC} echo-message"));
        feed(&mut s, ":irc.znc.in CAP alice ACK :server-time echo-message");
        feed(&mut s, ":irc.znc.in 001 alice :Welcome");
        feed(&mut s, ":irc.znc.in 376 alice :End of MOTD");
        assert_eq!(lines(&feed(&mut s, ":alice!a@h PRIVMSG *playback :PLAY * 0")).len(), 1);
    }

    #[test]
    fn our_own_line_to_a_service_opens_nothing_unless_the_user_opened_it() {
        // Sent from another client (self-message), or echoed: no line, and
        // the book holds no such query.
        let mut s = registered("server-time echo-message");
        for who in ["NickServ", "*status"] {
            let out = feed(&mut s, &format!("@time=2026-10-22T12:00:00.000Z :alice!a@h PRIVMSG {who} :IDENTIFY not-a-real-one"));
            assert!(silent(&out), "{who}: {out:?}");
            assert!(s.book().get(who).is_none(), "{who} was opened");
        }
        // The user writing there opens it: the pending line and its echo show.
        let out = s.command(Command::Say { network: "net".into(), target: "NickServ".into(), text: "HELP".into() }, now());
        assert_eq!(lines(&out).len(), 1);
        assert!(s.book().get("NickServ").is_some_and(|k| k.query));
        let out = feed(&mut s, "@time=2026-10-22T12:00:01.000Z :alice!a@h PRIVMSG NickServ :HELP");
        assert_eq!(lines(&out).iter().map(|(t, l)| (t.clone(), l.text.as_str())).collect::<Vec<_>>(), [(Target::Query("NickServ".into()), "HELP")]);
        // One the user opened shows our lines from elsewhere too.
        let mut s = registered("server-time");
        s.command(Command::Open { network: "net".into(), target: "*status".into() }, now());
        assert_eq!(lines(&feed(&mut s, ":alice!a@h PRIVMSG *status :ListNetworks")).len(), 1);
    }

    #[test]
    fn with_history_off_znc_s_playback_is_not_asked_for() {
        let mut s = Session::new("net", SessionConfig { chathistory: false, ..cfg() });
        s.start();
        let req = sent(&feed(&mut s, &format!(":irc.znc.in CAP * LS :{ZNC}")));
        assert_eq!(req, ["CAP REQ :message-tags server-time batch znc.in/self-message"]);
        // ZNC's own attach replay then comes plain, as news.
        feed(&mut s, ":irc.znc.in CAP alice ACK :message-tags server-time batch znc.in/self-message");
        feed(&mut s, ":irc.znc.in 001 alice :Welcome");
        assert!(plays(&feed(&mut s, ":irc.znc.in 376 alice :End of MOTD")).is_empty());
        let out = feed(&mut s, "@time=2026-10-22T10:00:00.000Z :bob!b@h PRIVMSG #test :old");
        assert_eq!(lines(&out).len(), 1, "{out:?}");
        // History on: asked for.
        let mut s = Session::new("net", cfg());
        s.start();
        let req = sent(&feed(&mut s, &format!(":irc.znc.in CAP * LS :{ZNC}")));
        assert_eq!(req, ["CAP REQ :message-tags server-time batch znc.in/self-message znc.in/playback"]);
    }

    #[test]
    fn empty_playback_batches_show_nothing() {
        let (mut s, _) = zncd(Book::default());
        for r in ["8f5180964ef46eeeae1b9d4f0d5de848", "9f9d51bc70ef21ca5c14f307980a29d8"] {
            assert!(feed(&mut s, &format!(":znc.in BATCH +{r} znc.in/playback #test")).is_empty());
            assert!(feed(&mut s, &format!(":znc.in BATCH -{r}")).is_empty());
        }
    }

    #[test]
    fn a_services_replay_opens_no_window() {
        let (mut s, _) = zncd(Book::default());
        for (r, who) in [("n", "NickServ"), ("z", "*status")] {
            feed(&mut s, &format!(":znc.in BATCH +{r} znc.in/playback {who}"));
            feed(&mut s, &format!("@batch={r};time=2026-10-22T10:01:00.000Z :{who}!s@services NOTICE alice :You are now identified"));
            let out = feed(&mut s, &format!(":znc.in BATCH -{r}"));
            assert!(histories(&out).is_empty(), "{out:?}");
            assert!(s.book().get(who).is_none(), "{who} was opened");
        }
        // Loose, the same.
        let (mut s, _) = zncd_with("server-time znc.in/playback", Book::default());
        let out = feed(&mut s, "@time=2026-10-22T10:01:00.000Z :*status!znc@znc.in PRIVMSG alice :You have no networks");
        assert!(out.iter().all(|o| !matches!(o, Output::Event(_))), "{out:?}");
        // One the user has open shows it.
        let mut book = Book::default();
        book.open("NickServ", true);
        let (mut s, _) = zncd(book);
        feed(&mut s, ":znc.in BATCH +n znc.in/playback NickServ");
        feed(&mut s, "@batch=n;time=2026-10-22T10:01:00.000Z :NickServ!s@services NOTICE alice :hi");
        assert_eq!(histories(&feed(&mut s, ":znc.in BATCH -n")).len(), 1);
    }

    /// Feeds a recorded ZNC replay into a session registered with `caps`
    /// at `at`, and checks it all came as history: `chan` in #test, and
    /// `fact dm` from bob.
    fn znc_replay_is_history(caps: &str, at: DateTime<Utc>, transcript: &str, chan: &[&str]) {
        let (mut s, _) = zncd_at(caps, Book::default(), at);
        let out: Vec<Output> = recorded(transcript).flat_map(|l| s.handle(Message::parse(l).unwrap(), at)).collect();
        let news: Vec<(Target, String)> = lines(&out).into_iter().filter(|(t, _)| *t != Target::Server).map(|(t, l)| (t, l.text)).collect();
        assert!(news.is_empty(), "came as news: {news:?}");
        let got = histories(&out);
        let said = |t: Target| got.iter().filter(|(target, ..)| *target == t).flat_map(|(_, l, _)| texts(l)).collect::<Vec<_>>();
        assert_eq!(said(Target::Channel("#test".into())), chan);
        assert_eq!(said(Target::Query("bob".into())), ["fact dm"]);
        assert!(got.iter().all(|(t, ..)| matches!(t, Target::Channel(c) if c == "#test") || *t == Target::Query("bob".into())), "{got:?}");
        assert!(s.book().get("*playback").is_none());
    }

    #[test]
    fn the_recorded_znc_replay_is_history_not_news() {
        // Batches don't need the clock: ours is days behind the recording.
        let caps = format!("{ZNC} echo-message");
        znc_replay_is_history(&caps, now(), include_str!("../tests/data/znc-1.10.3-play-batch.txt"), &["fact 1", "fact 2", "fact 3"]);
    }

    #[test]
    fn the_recorded_znc_replay_without_batches_is_history_too() {
        let chan = ["fact 1", "fact 2", "fact 3", "fact live", "fact self"];
        znc_replay_is_history("server-time znc.in/playback", recorded_at(), include_str!("../tests/data/znc-1.10.3-play-plain.txt"), &chan);
    }

    #[test]
    fn the_recorded_attach_then_play_reuses_batch_refs() {
        // The real attach: ZNC's caps, its stale-timed burst, our JOIN and
        // one empty batch per buffer. Then the PLAY's replay, in the same refs.
        let mut s = Session::new("net", cfg());
        s.start();
        let at = recorded_at();
        let mut out = Vec::new();
        for l in recorded(include_str!("../tests/data/znc-1.10.3-attach.txt")) {
            out.extend(s.handle(Message::parse(l).unwrap(), at));
        }
        assert_eq!(plays(&out), ["PRIVMSG *playback :PLAY * 0"]);
        assert!(histories(&out).is_empty(), "{out:?}");
        assert!(lines(&out).iter().all(|(t, _)| *t == Target::Server || *t == Target::Channel("#test".into())), "{out:?}");
        let out: Vec<Output> =
            recorded(include_str!("../tests/data/znc-1.10.3-play-batch.txt")).flat_map(|l| s.handle(Message::parse(l).unwrap(), at)).collect();
        assert!(lines(&out).iter().all(|(t, _)| *t == Target::Server), "{out:?}");
        let got = histories(&out);
        let said: Vec<(Target, Vec<&str>)> = got.iter().map(|(t, l, _)| (t.clone(), texts(l))).collect();
        assert_eq!(said, [(Target::Channel("#test".into()), vec!["fact 1", "fact 2", "fact 3"]), (Target::Query("bob".into()), vec!["fact dm"])]);
    }

    #[test]
    fn our_echoed_batch_replaces_the_pending_line() {
        let mut s = multiline("max-bytes=4096");
        let mut store = crate::store::Store::new(["net".to_owned()]);
        let apply = |store: &mut crate::store::Store, out: Vec<Output>| {
            out.into_iter()
                .filter_map(|o| match o {
                    Output::Event(e) => Some(store.apply(e)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        apply(&mut store, say(&mut s, "hello\nworld"));
        feed(&mut s, "@msgid=e1 :alice!a@h BATCH +srv1 draft/multiline #test");
        feed(&mut s, "@batch=srv1 :alice!a@h PRIVMSG #test hello");
        feed(&mut s, "@batch=srv1 :alice!a@h PRIVMSG #test world");
        let applied = apply(&mut store, feed(&mut s, ":alice!a@h BATCH -srv1"));
        assert!(matches!(applied[..], [crate::store::Applied::Replaced { .. }]), "{applied:?}");
        let buf = &store.networks[0].buffers[1];
        assert_eq!(buf.lines.len(), 1);
        assert_eq!((buf.lines[0].text.as_str(), buf.lines[0].delivery, buf.lines[0].msgid.as_deref()), ("hello\nworld", Delivery::Sent, Some("e1")));
    }

    #[test]
    fn an_unterminated_batch_is_flushed_not_leaked() {
        let mut s = multiline("max-bytes=4096");
        feed(&mut s, ":bob!b@h BATCH +x draft/multiline #test");
        feed(&mut s, "@batch=x :bob!b@h PRIVMSG #test :cut");
        feed(&mut s, "@batch=x :bob!b@h PRIVMSG #test :off");
        let got = lines(&s.end(now()));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1.text, "cut\noff");
        assert!(s.end(now()).is_empty());
        // The same ref opened again: the old one is shown, the new one collected.
        feed(&mut s, ":bob!b@h BATCH +y draft/multiline #test");
        feed(&mut s, "@batch=y :bob!b@h PRIVMSG #test :old");
        let got = lines(&feed(&mut s, ":bob!b@h BATCH +y draft/multiline #test"));
        assert_eq!(got[0].1.text, "old");
        feed(&mut s, "@batch=y :bob!b@h PRIVMSG #test :new");
        assert_eq!(lines(&feed(&mut s, ":bob!b@h BATCH -y"))[0].1.text, "new");
    }

    #[test]
    fn a_bridged_batch_is_unwrapped_per_line() {
        let mut s = multiline("max-bytes=4096");
        s.cfg.bridges = vec!["IrcBot".into()];
        let batch = |s: &mut Session, id: &str, texts: &[&str]| {
            feed(s, &format!("@msgid={id} :IrcBot!b@h BATCH +{id} draft/multiline #test"));
            for t in texts {
                feed(s, &format!("@batch={id} :IrcBot!b@h PRIVMSG #test :{t}"));
            }
            lines(&feed(s, &format!(":IrcBot!b@h BATCH -{id}")))
                .into_iter()
                .map(|(_, l)| (l.nick.unwrap_or_default(), l.text, l.msgid.unwrap_or_default()))
                .collect::<Vec<_>>()
        };
        // One name on every line: one message from that name.
        let got = batch(&mut s, "a", &["<hacker> one", "<hacker> two"]);
        assert_eq!(got, [("hacker".into(), "one\ntwo".into(), "a".into())]);
        // Mixed: each line on its own, with msgids kept apart.
        let got = batch(&mut s, "b", &["<hacker> one", "<other> two", "bot words"]);
        let want: Vec<(String, String, String)> = vec![
            ("hacker".into(), "one".into(), "b".into()),
            ("other".into(), "two".into(), "b:1".into()),
            ("IrcBot".into(), "bot words".into(), "b:2".into()),
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn a_split_bridged_message_keeps_its_repeated_lines() {
        // A pasted block through a bridge: two lines say the same at the
        // same time, and the store must keep both.
        let mut s = multiline("max-bytes=4096");
        s.cfg.bridges = vec!["IrcBot".into()];
        let mut out = feed(&mut s, "@msgid=c;time=2026-10-22T10:00:00.000Z :IrcBot!b@h BATCH +c draft/multiline #test");
        for t in ["<hacker> fn x() {", "<other> }", "<other> }"] {
            out.extend(feed(&mut s, &format!("@batch=c :IrcBot!b@h PRIVMSG #test :{t}")));
        }
        out.extend(feed(&mut s, ":IrcBot!b@h BATCH -c"));
        let mut store = crate::store::Store::new(["net".to_owned()]);
        for o in out {
            if let Output::Event(e) = o {
                store.apply(e);
            }
        }
        let b = store.buffer_ix(0, &Target::Channel("#test".into()));
        assert_eq!(store.networks[0].buffers[b].lines.iter().filter(|l| l.text == "}").count(), 2);
    }

    #[test]
    fn action_command() {
        let mut s = registered(ECHO);
        let out = s.command(Command::Action { network: "net".into(), target: "#test".into(), text: "waves".into() }, now());
        assert_eq!(sent(&out), ["PRIVMSG #test :\x01ACTION waves\x01"]);
    }

    #[test]
    fn own_join_part_and_members_route_quit_and_nick() {
        let mut s = registered(ECHO);
        let out = feed(&mut s, ":alice!a@h JOIN #test");
        assert!(out.contains(&Output::Event(Event::Joined { network: "net".into(), channel: "#test".into() })));
        feed(&mut s, ":srv 353 alice = #test :alice @bob +carol");
        feed(&mut s, ":srv 366 alice #test :End of /NAMES list");
        let (t, l) = lines(&feed(&mut s, ":bob!b@h QUIT :bye")).remove(0);
        assert_eq!((t, l.kind, l.text.as_str()), (Target::Channel("#test".into()), LineKind::Quit, "bob quit (bye)"));
        let (_, l) = lines(&feed(&mut s, ":carol!c@h NICK carla")).remove(0);
        assert_eq!(l.text, "carol is now known as carla");
        assert!(lines(&feed(&mut s, ":carol!c@h QUIT :gone")).is_empty(), "carol was renamed");
        let out = feed(&mut s, ":alice!a@h PART #test :later");
        assert!(out.contains(&Output::Event(Event::Parted { network: "net".into(), channel: "#test".into() })));
    }

    fn members_said(out: &[Output]) -> Vec<(String, Vec<String>)> {
        out.iter()
            .filter_map(|o| match o {
                Output::Event(Event::Members { channel, nicks, .. }) => Some((channel.clone(), nicks.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn members_go_up_when_they_change() {
        let mut s = registered(ECHO);
        feed(&mut s, ":alice!a@h JOIN #test");
        // NAMES in two parts: one list, at its end.
        assert!(members_said(&feed(&mut s, ":srv 353 alice = #test :alice @Bob")).is_empty());
        assert!(members_said(&feed(&mut s, ":srv 353 alice = #test :+carol")).is_empty());
        let names = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(members_said(&feed(&mut s, ":srv 366 alice #test :End")), [("#test".to_owned(), names(&["alice", "Bob", "carol"]))]);
        assert_eq!(members_said(&feed(&mut s, ":dave!d@h JOIN #test")), [("#test".to_owned(), names(&["alice", "Bob", "carol", "dave"]))]);
        assert_eq!(members_said(&feed(&mut s, ":Bob!b@h NICK :Robert")), [("#test".to_owned(), names(&["alice", "carol", "dave", "Robert"]))]);
        assert_eq!(members_said(&feed(&mut s, ":carol!c@h PART #test")), [("#test".to_owned(), names(&["alice", "dave", "Robert"]))]);
        assert_eq!(members_said(&feed(&mut s, ":srv KICK #test dave :bye")), [("#test".to_owned(), names(&["alice", "Robert"]))]);
        assert_eq!(members_said(&feed(&mut s, ":Robert!b@h QUIT :gone")), [("#test".to_owned(), names(&["alice"]))]);
        // Nothing changed: nothing said.
        assert!(members_said(&feed(&mut s, ":zed!z@h QUIT :not here")).is_empty());
        assert_eq!(members_said(&feed(&mut s, ":alice!a@h PART #test")), [("#test".to_owned(), vec![])]);
    }

    #[test]
    fn members_are_only_told_for_channels_we_are_in() {
        let mut s = registered(ECHO);
        feed(&mut s, ":alice!a@h JOIN #test");
        feed(&mut s, ":srv 353 alice = #test :alice bob");
        feed(&mut s, ":srv 366 alice #test :End");
        // NAMES for a channel we never joined.
        assert!(members_said(&feed(&mut s, ":srv 353 alice = #other :x y")).is_empty());
        assert!(members_said(&feed(&mut s, ":srv 366 alice #other :End")).is_empty());
        // A bare 366.
        assert!(members_said(&feed(&mut s, ":srv 366 alice #nowhere :End")).is_empty());
        // A part by someone who is not in the channel.
        assert!(members_said(&feed(&mut s, ":zed!z@h PART #test")).is_empty());
        // A part in a channel we are not in.
        assert!(members_said(&feed(&mut s, ":zed!z@h PART #other")).is_empty());
        assert!(!s.members.contains_key("#other"));
        // A join there is no news either.
        assert!(members_said(&feed(&mut s, ":zed!z@h JOIN #other")).is_empty());
        assert!(!s.members.contains_key("#other"));
    }

    #[test]
    fn own_nick_change() {
        let mut s = registered(ECHO);
        let out = feed(&mut s, ":alice!a@h NICK alicia");
        assert!(out.contains(&Output::Event(Event::OwnNick { network: "net".into(), nick: "alicia".into() })));
        assert_eq!(s.nick(), "alicia");
    }

    #[test]
    fn topics_kicks_modes() {
        let mut s = registered(ECHO);
        feed(&mut s, ":alice!a@h JOIN #test");
        let out = feed(&mut s, ":bob!b@h TOPIC #test :new topic");
        assert!(out.contains(&Output::Event(Event::Topic { network: "net".into(), channel: "#test".into(), topic: Some("new topic".into()) })));
        assert_eq!(lines(&out)[0].1.text, "bob changed the topic to: new topic");
        let out = feed(&mut s, ":srv 332 alice #test :old topic");
        assert!(out.contains(&Output::Event(Event::Topic { network: "net".into(), channel: "#test".into(), topic: Some("old topic".into()) })));
        assert_eq!(lines(&feed(&mut s, ":bob!b@h MODE #test +o carol"))[0].1.text, "bob set mode +o carol");
        let out = feed(&mut s, ":bob!b@h KICK #test alice :out");
        assert_eq!(lines(&out)[0].1.text, "alice was kicked by bob (out)");
        assert_eq!(lines(&out)[0].1.nick.as_deref(), Some("alice"));
        assert!(out.contains(&Output::Event(Event::Parted { network: "net".into(), channel: "#test".into() })));
    }

    #[test]
    fn formatting_codes_leave_the_text_and_are_kept() {
        let mut s = registered(ECHO);
        let (_, l) = lines(&feed(&mut s, ":bot!b@h PRIVMSG #test :\x02hide\x0f has \x03035,300cr\x0f")).remove(0);
        assert_eq!((l.text.as_str(), l.raw.as_deref()), ("hide has 5,300cr", Some("\x02hide\x0f has \x03035,300cr\x0f")));
        assert_eq!(l.spans().len(), 2);
        // Plain text keeps no copy.
        let (_, l) = lines(&feed(&mut s, ":bot!b@h NOTICE #test :plain")).remove(0);
        assert_eq!(l.raw, None);
    }

    #[test]
    fn numerics_and_errors_go_to_server_buffer() {
        let mut s = registered(ECHO);
        let (t, l) = lines(&feed(&mut s, ":srv 372 alice :- MOTD line")).remove(0);
        assert_eq!((t, l.kind, l.text.as_str()), (Target::Server, LineKind::Server, "- MOTD line"));
        // ERROR is kept as the reason for the close that follows.
        assert!(lines(&feed(&mut s, "ERROR :Closing link")).is_empty());
        assert_eq!(s.closing(), Some("Closing link"));
    }

    fn report(s: &mut Session, outcome: CertOutcome) -> (Vec<String>, Vec<(Target, String)>) {
        let out = s.cert_report(Some("#test"), outcome, now());
        (sent(&out), lines(&out).into_iter().map(|(t, l)| (t, l.text)).collect())
    }

    fn cert_texts(ls: &[(Target, String)]) -> Vec<&str> {
        ls.iter().map(|(_, t)| t.as_str()).collect()
    }

    #[test]
    fn cert_made_while_logged_in_is_added_to_the_account() {
        let fp = "ab".repeat(32);
        let (mut s, _) = to_sasl(None, plain(), "sasl=PLAIN");
        feed(&mut s, "AUTHENTICATE +");
        feed(&mut s, ":srv 900 alice alice!a@h alice :You are now logged in as alice");
        feed(&mut s, ":srv 903 alice :ok");
        feed(&mut s, ":srv 001 alice :hi");
        let (sends, ls) = report(&mut s, CertOutcome::Made { path: "/c/net.pem".into(), fingerprint: fp.clone() });
        assert_eq!(sends, [format!("PRIVMSG NickServ :CERT ADD {fp}")]);
        assert!(ls.iter().all(|(t, _)| *t == Target::Channel("#test".into())));
        let got: Vec<String> = ls.into_iter().map(|(_, t)| t).collect();
        assert_eq!(
            got,
            [
                "Made a certificate for net: /c/net.pem".to_owned(),
                format!("Fingerprint: {fp}"),
                format!("For ircd.yaml (an oper block): certfp: \"{fp}\""),
                "/reconnect to log in with it.".to_owned(),
            ]
        );
    }

    #[test]
    fn cert_made_logged_out_says_to_log_in() {
        let mut s = registered(ECHO);
        let (sends, ls) = report(&mut s, CertOutcome::Made { path: "/c/net.pem".into(), fingerprint: "cd".repeat(32) });
        assert!(sends.is_empty());
        assert!(cert_texts(&ls).contains(&"Log in, then /cert again to add it to your account."));
    }

    #[test]
    fn cert_status_lines() {
        let fp = "ab".repeat(32);
        let have = || CertOutcome::Have { path: "/c/net.pem".into(), fingerprint: "ab".repeat(32) };
        // Logged in with it.
        let (mut s, _) = to_sasl(presented(), None, "sasl=EXTERNAL");
        feed(&mut s, "AUTHENTICATE +");
        feed(&mut s, ":srv 900 alice alice!a@h alice :in");
        feed(&mut s, ":srv 903 alice :ok");
        let (sends, ls) = report(&mut s, have());
        assert!(sends.is_empty(), "already on the account");
        assert_eq!(cert_texts(&ls)[0], "Certificate: /c/net.pem");
        assert_eq!(cert_texts(&ls)[1], format!("Fingerprint: {fp}"));
        assert_eq!(*cert_texts(&ls).last().unwrap(), "In use: logged in with it.");
        // Refused, password used: it is added.
        let (mut s, _) = to_sasl(presented(), plain(), "sasl=PLAIN,EXTERNAL");
        feed(&mut s, "AUTHENTICATE +");
        feed(&mut s, ":srv 904 alice :no");
        feed(&mut s, "AUTHENTICATE +");
        feed(&mut s, ":srv 900 alice alice!a@h alice :in");
        feed(&mut s, ":srv 903 alice :ok");
        let (sends, ls) = report(&mut s, have());
        assert_eq!(sends, [format!("PRIVMSG NickServ :CERT ADD {fp}")]);
        assert!(cert_texts(&ls).contains(&"In use, but the server refused it; logged in with your password."));
        // Presented, no SASL login.
        let (mut s, _) = to_sasl(presented(), None, "server-time");
        assert!(cert_texts(&report(&mut s, have()).1).contains(&"Presented, not used to log in."));
        // Made after this connection began.
        let mut s = registered(ECHO);
        assert!(cert_texts(&report(&mut s, have()).1).contains(&"Not in use yet: /reconnect to use it."));
    }

    #[test]
    fn cert_other_outcomes() {
        let mut s = registered(ECHO);
        assert_eq!(
            cert_texts(&report(&mut s, CertOutcome::ConfirmFirst).1),
            ["Replacing the certificate stops the old fingerprint working for NickServ and your oper block. /cert new confirm to replace it."]
        );
        let fp = "ef".repeat(32);
        let ls = report(&mut s, CertOutcome::Configured { path: "/own.pem".into(), fingerprint: fp.clone() }).1;
        assert_eq!(*cert_texts(&ls).last().unwrap(), "Set in config.toml (sasl.external); /cert makes nothing.");
        assert_eq!(cert_texts(&report(&mut s, CertOutcome::ConfiguredNoNew).1), ["Set in config.toml (sasl.external); /cert makes nothing."]);
        let (_, ls) = report(&mut s, CertOutcome::Failed("can't read /c/net.pem: denied".into()));
        assert_eq!(cert_texts(&ls), ["Certificate: can't read /c/net.pem: denied"]);
        assert_eq!(cert_texts(&report(&mut s, CertOutcome::NoPlace).1), ["Certificates aren't available here."]);
    }

    fn whois(s: &mut Session, nick: &str, window: Option<&str>) -> Vec<String> {
        sent(&s.command(Command::Whois { network: "net".into(), nick: nick.into(), window: window.map(str::to_owned) }, now()))
    }

    #[test]
    fn whois_replies_read_as_sentences_in_the_asking_window() {
        let mut s = registered(ECHO);
        assert_eq!(whois(&mut s, "Hide", Some("#test")), ["WHOIS Hide"]);
        let here = Target::Channel("#test".into());
        let said = |s: &mut Session, raw: &str| {
            let out = lines(&feed(s, raw));
            assert_eq!(out.len(), 1, "{raw}: {out:?}");
            let (t, l) = out.into_iter().next().unwrap();
            assert_eq!(l.kind, LineKind::Server);
            (t, l.text)
        };
        let cases = [
            (":srv 311 alice hide ~u xsdk.irc * :Hide Away", "hide is ~u@xsdk.irc (Hide Away)"),
            (":srv 319 alice hide :~#bofh ~#ibmrox", "hide is in ~#bofh ~#ibmrox"),
            (":srv 312 alice hide c.s8i.io :s8i IRC", "hide is on c.s8i.io (s8i IRC)"),
            (":srv 313 alice hide :is a meat popsicle", "hide is a meat popsicle"),
            (":srv 330 alice hide hideacct :is logged in as", "hide is logged in as hideacct"),
            (":srv 301 alice hide :gone fishing", "hide is away: gone fishing"),
            (":srv 338 alice hide 142.188.130.83 :Actual user@host, Actual IP", "hide's actual host is 142.188.130.83"),
            (":srv 379 alice hide :is using modes +Z", "hide is using modes +Z"),
            (":srv 671 alice hide :is using a secure connection", "hide is using a secure connection"),
            (":srv 276 alice hide :has client certificate fingerprint abc123", "hide has client certificate fingerprint abc123"),
            (":srv 320 alice hide :is a bot", "hide is a bot"),
            (":srv 399 alice hide some thing :odd", "hide some thing odd"),
        ];
        for (raw, want) in cases {
            assert_eq!(said(&mut s, raw), (here.clone(), want.to_owned()), "{raw}");
        }
        // Idle and sign-on: seconds as a duration, the time as a date.
        let (t, text) = said(&mut s, ":srv 317 alice hide 390 1792552267 :seconds idle, signon time");
        let on = DateTime::from_timestamp(1_792_552_267, 0).unwrap().with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M");
        assert_eq!((t, text), (here.clone(), format!("hide has been idle 6m 30s, signed on {on}")));
        // The end shows nothing, and the next reply is unasked.
        assert!(lines(&feed(&mut s, ":srv 318 alice hide :End of /WHOIS list")).is_empty());
        assert_eq!(said(&mut s, ":srv 319 alice hide :#x"), (Target::Server, "hide is in #x".to_owned()));
    }

    #[test]
    fn whois_without_a_window_and_for_no_one() {
        let mut s = registered(ECHO);
        whois(&mut s, "ghost", None);
        let (t, l) = lines(&feed(&mut s, ":srv 401 alice ghost :No such nick")).remove(0);
        assert_eq!((t, l.text.as_str()), (Target::Server, "ghost: No such nick"));
        whois(&mut s, "bob", Some("bob"));
        let (t, _) = lines(&feed(&mut s, ":srv 311 alice bob b h * :Bob")).remove(0);
        assert_eq!(t, Target::Query("bob".into()));
        // A 401 nobody asked about (a message to someone gone) reads as before.
        let (_, l) = lines(&feed(&mut s, ":srv 401 alice carol :No such nick/channel")).remove(0);
        assert_eq!(l.text, "carol No such nick/channel");
    }

    #[test]
    fn simple_commands() {
        let mut s = registered(ECHO);
        let n = || "net".to_owned();
        assert_eq!(sent(&s.command(Command::Join { network: n(), channel: "#x".into(), key: Some("k".into()) }, now())), ["JOIN #x k"]);
        assert_eq!(sent(&s.command(Command::Part { network: n(), channel: "#x".into(), reason: None }, now())), ["PART #x"]);
        assert_eq!(sent(&s.command(Command::Nick { network: n(), nick: "z".into() }, now())), ["NICK z"]);
        assert_eq!(sent(&s.command(Command::Raw { network: n(), line: "WHO #x".into() }, now())), ["WHO #x"]);
        let bad = s.command(Command::Raw { network: n(), line: "".into() }, now());
        assert_eq!(lines(&bad)[0].1.kind, LineKind::Error);
        let out = s.command(Command::Disconnect { network: n(), reason: Some("bye".into()) }, now());
        assert_eq!(sent(&out), ["QUIT bye"]);
        assert!(out.contains(&Output::Quit), "a quit is not a failure: {out:?}");
    }

    #[test]
    fn quit_and_nick_lines_keep_channel_spelling() {
        let mut s = registered(ECHO);
        feed(&mut s, ":alice!a@h JOIN #Test");
        feed(&mut s, ":srv 353 alice = #Test :alice @bob +carol");
        let (t, _) = lines(&feed(&mut s, ":bob!b@h QUIT :bye")).remove(0);
        assert_eq!(t, Target::Channel("#Test".into()));
        let (t, _) = lines(&feed(&mut s, ":carol!c@h NICK carla")).remove(0);
        assert_eq!(t, Target::Channel("#Test".into()));
    }

    /// A reconnect of `registered`'s session: the next connection, registered.
    fn reregister(s: &mut Session) {
        s.start();
        feed(s, &format!(":srv CAP * LS :{ECHO}"));
        feed(s, &format!(":srv CAP alice ACK :{ECHO}"));
        feed(s, ":srv 001 alice :hi");
        feed(s, ":srv 005 alice CHANTYPES=# PREFIX=(ov)@+ :are supported");
    }

    #[test]
    fn a_reconnect_rejoins_quietly_but_other_joins_show() {
        let mut s = registered(ECHO);
        assert_eq!(lines(&feed(&mut s, ":alice!a@h JOIN #test")).len(), 1, "the first join shows");
        reregister(&mut s);
        // A connection that ends before rejoining doesn't make it news.
        reregister(&mut s);
        let out = feed(&mut s, ":alice!a@h JOIN #test");
        assert!(lines(&out).is_empty(), "{out:?}");
        assert!(out.contains(&Output::Event(Event::Joined { network: "net".into(), channel: "#test".into() })), "{out:?}");
        assert_eq!(lines(&feed(&mut s, ":alice!a@h JOIN #new")).len(), 1, "a channel we weren't in");
        assert_eq!(lines(&feed(&mut s, ":bob!b@h JOIN #test")).len(), 1, "someone else's live join");
        feed(&mut s, ":alice!a@h PART #test");
        assert_eq!(lines(&feed(&mut s, ":alice!a@h JOIN #test")).len(), 1, "joined again by hand");
    }

    #[test]
    fn reconnect_joins_shows_the_rejoin() {
        let mut s = registered(ECHO);
        s.cfg.reconnect_joins = true;
        feed(&mut s, ":alice!a@h JOIN #test");
        reregister(&mut s);
        assert_eq!(lines(&feed(&mut s, ":alice!a@h JOIN #test")).len(), 1);
    }

    /// The latest page after our join, holding a join, a part, a quit and
    /// a message: its texts, with `reconnect_joins` as given.
    fn caught_up(reconnect_joins: bool) -> (Session, Vec<String>) {
        let mut s = historied("draft/event-playback", 50, Book::default());
        s.cfg.reconnect_joins = reconnect_joins;
        let (_, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        feed(&mut s, &format!("@label={label} :srv BATCH +h chathistory #test"));
        for e in [
            "@batch=h;time=2026-10-22T10:00:00.000Z;msgid=c1 :erin!e@h JOIN #test",
            "@batch=h;time=2026-10-22T10:00:01.000Z;msgid=c2 :bob!b@h PRIVMSG #test :still here",
            "@batch=h;time=2026-10-22T10:00:02.000Z;msgid=c3 :erin!e@h PART #test :bye",
            "@batch=h;time=2026-10-22T10:00:03.000Z;msgid=c4 :dan!d@h QUIT :gone",
        ] {
            feed(&mut s, e);
        }
        let got = histories(&feed(&mut s, ":srv BATCH -h"));
        let texts = got.iter().flat_map(|(_, l, _)| l.iter().map(|l| l.text.clone())).collect();
        (s, texts)
    }

    #[test]
    fn catching_up_leaves_out_joins_parts_and_quits() {
        let (_, texts) = caught_up(false);
        assert_eq!(texts, ["still here"]);
        let (_, texts) = caught_up(true);
        assert_eq!(texts, ["erin joined", "still here", "erin left (bye)", "dan quit (gone)"]);
    }

    #[test]
    fn scrolling_back_still_shows_joins() {
        let (mut s, _) = caught_up(false);
        let (wire, label) = asked(&older(&mut s, "#test"));
        assert!(wire.starts_with("CHATHISTORY BEFORE #test"), "{wire}");
        feed(&mut s, &format!("@label={label} :srv BATCH +o chathistory #test"));
        feed(&mut s, "@batch=o;time=2026-10-22T09:00:00.000Z;msgid=o1 :erin!e@h JOIN #test");
        feed(&mut s, "@batch=o;time=2026-10-22T09:00:01.000Z;msgid=o2 :erin!e@h PRIVMSG #test :hi");
        let got = histories(&feed(&mut s, ":srv BATCH -o"));
        assert_eq!(texts(&got[0].1), ["erin joined", "hi"]);
    }

    #[test]
    fn a_bouncer_replay_leaves_out_joins_parts_and_quits() {
        let (mut s, _) = zncd(Book::default());
        feed(&mut s, OUR_JOIN);
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:00:00.000Z :bob!b@h JOIN #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:00:01.000Z :bob!b@h PRIVMSG #test :back");
        feed(&mut s, "@batch=p;time=2026-10-22T10:00:02.000Z :bob!b@h QUIT :gone");
        let got = histories(&feed(&mut s, ":znc.in BATCH -p"));
        assert_eq!(texts(&got[0].1), ["back"]);
    }

    #[test]
    fn replayed_events_read_as_live_ones_but_change_nothing() {
        let mut s = historied("draft/event-playback", 50, Book::default());
        s.cfg.reconnect_joins = true;
        let (_, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        feed(&mut s, ":srv 353 alice = #test :alice dan");
        feed(&mut s, &format!("@label={label} :srv BATCH +h chathistory #test"));
        let events = [
            "@batch=h;time=2026-10-22T10:00:00.000Z;msgid=e1 :erin!e@h JOIN #test",
            "@batch=h;time=2026-10-22T10:00:01.000Z;msgid=e2 :erin!e@h NICK erin_",
            "@batch=h;time=2026-10-22T10:00:02.000Z;msgid=e3 :erin_!e@h PART #test :bye",
            "@batch=h;time=2026-10-22T10:00:03.000Z;msgid=e4 :dan!d@h QUIT :gone",
            "@batch=h;time=2026-10-22T10:00:04.000Z;msgid=e5 :op!o@h MODE #test +o dan",
            "@batch=h;time=2026-10-22T10:00:05.000Z;msgid=e6 :op!o@h TOPIC #test :old topic",
            "@batch=h;time=2026-10-22T10:00:06.000Z;msgid=e7 :op!o@h KICK #test dan :out",
            "@batch=h;time=2026-10-22T10:00:07.000Z;msgid=e8 :dan!d@h QUIT :x",
            "@batch=h;time=2026-10-22T10:00:08.000Z;msgid=e9 :alice!a@h PART #test",
        ];
        for e in events {
            assert!(feed(&mut s, e).is_empty(), "{e}");
        }
        let out = feed(&mut s, ":srv BATCH -h");
        assert!(!out.iter().any(|o| matches!(o, Output::Event(Event::Parted { .. } | Event::Peer { .. }))), "{out:?}");
        let got = histories(&out);
        let lines = &got[0].1;
        assert_eq!(
            texts(lines),
            [
                "erin joined",
                "erin is now known as erin_",
                "erin_ left (bye)",
                "dan quit (gone)",
                "op set mode +o dan",
                "op changed the topic to: old topic",
                "dan was kicked by op (out)",
                "dan quit (x)",
                "alice left"
            ]
        );
        let kinds: Vec<LineKind> = lines.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            [LineKind::Join, LineKind::Nick, LineKind::Part, LineKind::Quit, LineKind::Mode, LineKind::Topic, LineKind::Kick, LineKind::Quit, LineKind::Part]
        );
        assert!(lines[8].own);
        // The past is not now: nobody joined or left our member lists, dan
        // (kicked and quit, back then) is still here, and so are we.
        assert!(s.channels_with("erin").is_empty() && s.channels_with("erin_").is_empty());
        assert_eq!(s.channels_with("dan"), ["#test"]);
        assert_eq!(s.channels_with("alice"), ["#test"]);
    }

    #[test]
    fn targets_open_the_queries_that_were_busy_while_away() {
        let mut book = Book::default();
        book.note("#test", false, &[Line { msgid: Some("c1".into()), time: "2026-10-22T09:00:00Z".parse().unwrap(), ..local_line() }]);
        let mut s = Session::new("net", SessionConfig { history_page: Some(20), ..cfg() }).with_book(book);
        s.start();
        feed(&mut s, ":srv CAP * LS :batch server-time labeled-response draft/chathistory");
        feed(&mut s, ":srv CAP alice ACK :batch server-time labeled-response draft/chathistory");
        feed(&mut s, ":srv 001 alice :hi");
        feed(&mut s, ":srv 005 alice CHANTYPES=# CHATHISTORY=50 :are supported");
        let out = feed(&mut s, ":srv 376 alice :End of MOTD");
        // From the newest line held to an hour from now.
        let (wire, label) = asked(&out);
        assert_eq!(wire, "CHATHISTORY TARGETS timestamp=2026-10-22T09:00:00.000Z timestamp=2026-10-22T13:00:00.000Z 20");
        feed(&mut s, &format!("@label={label} :srv BATCH +t draft/chathistory-targets"));
        for t in ["bob 2026-10-22T11:00:00.000Z", "#test 2026-10-22T11:30:00.000Z", "alice 2026-10-22T11:40:00.000Z"] {
            assert!(feed(&mut s, &format!("@batch=t :srv CHATHISTORY TARGETS {t}")).is_empty());
        }
        let out = feed(&mut s, ":srv BATCH -t");
        // Only bob: not a channel, not us.
        assert_eq!(asked(&out).0, "CHATHISTORY LATEST bob * 20");
        assert_eq!(s.book().queries(), ["bob"]);
    }

    #[test]
    fn with_nothing_held_targets_look_back_a_week() {
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, ":srv CAP * LS :batch server-time draft/chathistory");
        feed(&mut s, ":srv CAP alice ACK :batch server-time draft/chathistory");
        feed(&mut s, ":srv 001 alice :hi");
        let out = feed(&mut s, ":srv 422 alice :MOTD File is missing");
        assert_eq!(sent(&out), ["CHATHISTORY TARGETS timestamp=2026-10-15T12:00:00.000Z timestamp=2026-10-22T13:00:00.000Z 100"]);
    }

    #[test]
    fn a_server_that_sends_no_motd_end_syncs_at_its_first_other_line() {
        // Some bouncers send neither 376 nor 422; registration still ends.
        let mut s = Session::new("net", cfg());
        s.start();
        feed(&mut s, ":srv CAP * LS :batch server-time draft/chathistory");
        feed(&mut s, ":srv CAP alice ACK :batch server-time draft/chathistory");
        feed(&mut s, ":srv 001 alice :hi");
        assert!(sent(&feed(&mut s, ":srv 005 alice CHANTYPES=# :are supported")).is_empty());
        let out = feed(&mut s, ":alice!a@h JOIN #test");
        assert!(sent(&out).contains(&"CHATHISTORY TARGETS timestamp=2026-10-15T12:00:00.000Z timestamp=2026-10-22T13:00:00.000Z 100".to_owned()), "{out:?}");
        // Once synced, a late MOTD end changes nothing.
        assert!(sent(&feed(&mut s, ":srv 376 alice :End of MOTD")).is_empty());
    }

    #[test]
    fn only_our_targets_answer_opens_queries_and_held_ones_are_not_asked_twice() {
        // Answered already (by `historied`): a TARGETS batch now is not ours.
        let mut s = historied("", 50, Book::default());
        feed(&mut s, ":srv BATCH +t draft/chathistory-targets");
        feed(&mut s, "@batch=t :srv CHATHISTORY TARGETS bob 2026-10-22T11:00:00.000Z");
        assert!(sent(&feed(&mut s, ":srv BATCH -t")).is_empty());
        assert!(s.book().queries().is_empty());

        // zoe's query is open, so the end of MOTD synced it with the rest.
        let mut book = Book::default();
        book.open("zoe", true);
        let mut s = Session::new("net", SessionConfig { history_page: Some(20), ..cfg() }).with_book(book);
        s.start();
        feed(&mut s, ":srv CAP * LS :batch server-time labeled-response draft/chathistory");
        feed(&mut s, ":srv CAP alice ACK :batch server-time labeled-response draft/chathistory");
        feed(&mut s, ":srv 001 alice :hi");
        let out = feed(&mut s, ":srv 376 alice :End of MOTD");
        let label = |o: &[Output], sub: &str| {
            o.iter().find_map(|o| match o {
                Output::Send(m) if m.params.first().map(String::as_str) == Some(sub) => m.tag("label").map(str::to_owned),
                _ => None,
            })
        };
        let (zoe, targets) = (label(&out, "LATEST").unwrap(), label(&out, "TARGETS").unwrap());
        feed(&mut s, &format!("@label={zoe} :srv ACK"));
        feed(&mut s, &format!("@label={targets} :srv BATCH +t draft/chathistory-targets"));
        feed(&mut s, "@batch=t :srv CHATHISTORY TARGETS Zoe 2026-10-22T11:00:00.000Z");
        assert!(sent(&feed(&mut s, ":srv BATCH -t")).is_empty());
        assert!(s.inflight.is_empty());
    }

    /// Registered with labels and server-time, `page` lines a page: the
    /// session and what the end of MOTD sent (TARGETS among it).
    fn discovering(page: usize, book: Book) -> (Session, Vec<Output>) {
        let mut s = Session::new("net", SessionConfig { history_page: Some(page), ..cfg() }).with_book(book);
        s.start();
        feed(&mut s, ":srv CAP * LS :batch server-time labeled-response draft/chathistory");
        feed(&mut s, ":srv CAP alice ACK :batch server-time labeled-response draft/chathistory");
        feed(&mut s, ":srv 001 alice :hi");
        feed(&mut s, ":srv 005 alice CHANTYPES=# CHATHISTORY=50 :are supported");
        let out = feed(&mut s, ":srv 376 alice :End of MOTD");
        (s, out)
    }

    fn week_back() -> DateTime<Utc> {
        "2026-10-15T12:00:00Z".parse().unwrap()
    }

    /// Every line sent, without its label.
    fn bare(out: &[Output]) -> Vec<String> {
        out.iter()
            .filter_map(|o| match o {
                Output::Send(m) => Some(Message { tags: m.tags.iter().filter(|(k, _)| k != "label").cloned().collect(), ..m.clone() }.to_wire()),
                _ => None,
            })
            .collect()
    }

    /// The label of the CHATHISTORY `sub` request in `out`.
    fn label_of(out: &[Output], sub: &str) -> String {
        out.iter()
            .find_map(|o| match o {
                Output::Send(m) if m.command == "CHATHISTORY" && m.params.first().map(String::as_str) == Some(sub) => m.tag("label").map(str::to_owned),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {sub} in {out:?}"))
    }

    /// Answers the TARGETS in `out` with `names` (`"nick time"`), closed.
    fn answer_targets(s: &mut Session, out: &[Output], names: &[&str]) -> Vec<Output> {
        feed(s, &format!("@label={} :srv BATCH +t draft/chathistory-targets", label_of(out, "TARGETS")));
        for n in names {
            assert!(feed(s, &format!("@batch=t :srv CHATHISTORY TARGETS {n}")).is_empty());
        }
        feed(s, ":srv BATCH -t")
    }

    #[test]
    fn targets_never_open_services_or_malformed_names() {
        let mut book = Book::default();
        book.open("NickServ", true);
        book.open("zoe", true);
        let (mut s, out) = discovering(20, book);
        // A services query the user opened is not backfilled on its own.
        assert!(!bare(&out).iter().any(|l| l.contains("NickServ")), "{out:?}");
        assert!(bare(&out).contains(&"CHATHISTORY LATEST zoe * 20".to_owned()));
        let at = "2026-10-22T11:00:00.000Z";
        let names =
            [format!("nickserv {at}"), format!("ChanServ {at}"), format!("bad\x01nick {at}"), format!("FooServ {at}"), format!("bob {at}"), ":".to_owned()];
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let out = answer_targets(&mut s, &out, &names);
        // No suffix rule: FooServ is someone.
        assert_eq!(bare(&out), ["CHATHISTORY LATEST FooServ * 20", "CHATHISTORY LATEST bob * 20"]);
        assert_eq!(s.book().queries(), ["FooServ", "NickServ", "bob", "zoe"]);
        // Opened by the user, a services query is theirs to read.
        let out = s.command(Command::Open { network: "net".into(), target: "ChanServ".into() }, now());
        assert_eq!(bare(&out), ["CHATHISTORY LATEST ChanServ * 20"]);
    }

    #[test]
    fn markread_from_the_server_is_the_read_marker() {
        let mut s = historied("draft/read-marker", 50, Book::default());
        let out = feed(&mut s, ":srv MARKREAD #test timestamp=2026-10-22T10:00:00.000Z");
        assert_eq!(
            out,
            [Output::Event(Event::ReadMarker {
                network: "net".into(),
                target: Target::Channel("#test".into()),
                time: Some("2026-10-22T10:00:00Z".parse().unwrap())
            })]
        );
        let out = feed(&mut s, ":srv MARKREAD bob *");
        assert_eq!(out, [Output::Event(Event::ReadMarker { network: "net".into(), target: Target::Query("bob".into()), time: None })]);
    }

    #[test]
    fn a_malformed_markread_is_no_time_or_nothing() {
        let mut s = historied("draft/read-marker", 50, Book::default());
        let out = feed(&mut s, ":srv MARKREAD #test timestamp=garbage");
        assert_eq!(out, [Output::Event(Event::ReadMarker { network: "net".into(), target: Target::Channel("#test".into()), time: None })]);
        assert!(feed(&mut s, ":srv MARKREAD #test").is_empty());
    }

    #[test]
    fn marking_read_tells_the_server_only_when_it_takes_markers() {
        let time: DateTime<Utc> = "2026-10-22T10:00:00.5Z".parse().unwrap();
        let mark = Command::MarkRead { network: "net".into(), target: "#test".into(), time };
        let mut s = historied("draft/read-marker", 50, Book::default());
        assert_eq!(sent(&s.command(mark.clone(), now())), ["MARKREAD #test timestamp=2026-10-22T10:00:00.500Z"]);
        let mut s = historied("", 50, Book::default());
        assert!(s.command(mark, now()).is_empty());
    }

    #[test]
    fn a_query_brought_up_to_date_asks_for_its_marker() {
        let mut s = historied("draft/read-marker", 50, Book::default());
        let out = s.command(Command::Open { network: "net".into(), target: "bob".into() }, now());
        let wire = sent(&out);
        assert!(wire.contains(&"MARKREAD bob".to_owned()), "{wire:?}");
        assert!(wire.iter().any(|l| l.ends_with("CHATHISTORY LATEST bob * 20")), "{wire:?}");
        // Without the cap, no MARKREAD.
        let mut s = historied("", 50, Book::default());
        let wire = sent(&s.command(Command::Open { network: "net".into(), target: "bob".into() }, now()));
        assert!(!wire.iter().any(|l| l.starts_with("MARKREAD")), "{wire:?}");
    }

    #[test]
    fn services_queries_the_session_opened_are_not_asked_for_markers() {
        let mut book = Book::default();
        book.open("NickServ", true);
        book.open("bob", true);
        let mut s = historied("draft/read-marker", 50, book);
        // `sync` ran at registration inside `historied`; run it again via a fresh session.
        let mut s2 = Session::new("net", SessionConfig { history_page: Some(20), ..cfg() }).with_book(s.take_book());
        s2.start();
        feed(&mut s2, ":srv CAP * LS :message-tags server-time batch labeled-response draft/chathistory draft/read-marker");
        feed(&mut s2, ":srv CAP alice ACK :message-tags server-time batch labeled-response draft/chathistory draft/read-marker");
        feed(&mut s2, ":srv 001 alice :hi");
        let out = feed(&mut s2, ":srv 005 alice CHANTYPES=# CHATHISTORY=50 :are supported");
        let mut wire = sent(&out);
        wire.extend(sent(&feed(&mut s2, ":srv 376 alice :End of MOTD")));
        assert!(wire.contains(&"MARKREAD bob".to_owned()), "{wire:?}");
        assert!(!wire.iter().any(|l| l.contains("NickServ")), "{wire:?}");
        // Opened by the user, it is theirs.
        let wire = sent(&s2.command(Command::Open { network: "net".into(), target: "NickServ".into() }, now()));
        assert!(wire.contains(&"MARKREAD NickServ".to_owned()), "{wire:?}");
    }

    #[test]
    fn targets_cut_off_by_a_drop_ask_again_from_the_old_point() {
        let mut book = held();
        book.set_discovered("2026-10-22T08:00:00Z".parse().unwrap());
        let (mut s, out) = discovering(20, book);
        assert_eq!(bare(&out), ["CHATHISTORY TARGETS timestamp=2026-10-22T08:00:00.000Z timestamp=2026-10-22T13:00:00.000Z 20"]);
        // The channel catches up past that point; TARGETS never answers.
        let (_, label) = asked(&feed(&mut s, OUR_JOIN));
        page(&mut s, Some(&label), "a", &["m1"]);
        s.end(now());
        let book = s.take_book();
        assert_eq!(book.last_seen(), Some("2026-10-22T11:00:00Z".parse().unwrap()));
        assert_eq!(book.discovered(), Some("2026-10-22T08:00:00Z".parse().unwrap()));

        // The next connection still asks from there, and an answer in full
        // moves the point to when it was asked.
        let (mut s, out) = discovering(20, book);
        assert_eq!(bare(&out), ["CHATHISTORY TARGETS timestamp=2026-10-22T08:00:00.000Z timestamp=2026-10-22T13:00:00.000Z 20"]);
        answer_targets(&mut s, &out, &[]);
        assert_eq!(s.book().discovered(), Some(now()));
        let (_, out) = discovering(20, s.take_book());
        assert_eq!(bare(&out), ["CHATHISTORY TARGETS timestamp=2026-10-22T11:00:00.000Z timestamp=2026-10-22T13:00:00.000Z 20"]);
    }

    #[test]
    fn a_full_targets_answer_asks_on_from_its_last_name() {
        let (mut s, out) = discovering(2, Book::default());
        assert_eq!(bare(&out), ["CHATHISTORY TARGETS timestamp=2026-10-15T12:00:00.000Z timestamp=2026-10-22T13:00:00.000Z 2"]);
        let out = answer_targets(&mut s, &out, &["bob 2026-10-22T11:00:00.000Z", "carol 2026-10-22T11:30:00.000Z"]);
        assert_eq!(
            bare(&out),
            [
                "CHATHISTORY LATEST bob * 2",
                "CHATHISTORY LATEST carol * 2",
                "CHATHISTORY TARGETS timestamp=2026-10-22T11:30:00.000Z timestamp=2026-10-22T13:00:00.000Z 2"
            ]
        );
        // Not all found yet: still where it asked from.
        assert_eq!(s.book().discovered(), Some(week_back()));
        let out = answer_targets(&mut s, &out, &["carol 2026-10-22T11:30:00.000Z"]);
        assert!(bare(&out).is_empty(), "{out:?}");
        assert_eq!(s.book().discovered(), Some(now()));
    }

    #[test]
    fn targets_follow_ups_are_bounded() {
        let (mut s, mut out) = discovering(1, Book::default());
        let mut asked_for = 1;
        for i in 0.. {
            let name = format!("n{i} 2026-10-22T11:{i:02}:00.000Z");
            out = answer_targets(&mut s, &out, &[&name]);
            if !bare(&out).iter().any(|l| l.starts_with("CHATHISTORY TARGETS")) {
                break;
            }
            asked_for += 1;
        }
        assert_eq!(asked_for, history::MAX_TARGETS_PAGES);
        // Given up, not done: the next connection looks from the start again.
        assert_eq!(s.book().discovered(), Some(week_back()));
        assert!(!s.inflight.contains_key(history::TARGETS));
    }

    #[test]
    fn a_full_targets_answer_that_does_not_move_on_stops() {
        let (mut s, out) = discovering(1, Book::default());
        let out = answer_targets(&mut s, &out, &["bob 2026-10-15T12:00:00.000Z"]);
        assert_eq!(bare(&out), ["CHATHISTORY LATEST bob * 1"]);
        assert_eq!(s.book().discovered(), Some(week_back()));
    }

    #[test]
    fn without_chathistory_a_timed_line_gets_a_made_up_msgid() {
        let mut s = registered(ECHO);
        let (t, l) = lines(&feed(&mut s, "@time=2026-10-22T10:00:00.250Z :bob!b@h PRIVMSG #test :hi")).remove(0);
        let id = l.msgid.clone().expect("made up");
        assert!(crate::msgid::is_made_up(&id), "{id}");
        assert_eq!(id, crate::msgid::made_up(&t, &l));
        // Untimed: our clock, which differs between copies, so no id.
        assert_eq!(lines(&feed(&mut s, ":bob!b@h PRIVMSG #test :hi"))[0].1.msgid, None);
        // The server's own msgid stays.
        let srv = lines(&feed(&mut s, "@time=2026-10-22T10:00:00.250Z;msgid=srv1 :bob!b@h PRIVMSG #test :hi")).remove(0).1;
        assert_eq!(srv.msgid.as_deref(), Some("srv1"));
        // Never in the server buffer.
        assert_eq!(lines(&feed(&mut s, "@time=2026-10-22T10:00:00.250Z :srv NOTICE alice :hello"))[0].1.msgid, None);
        // Event lines too: a timed JOIN.
        let join = lines(&feed(&mut s, "@time=2026-10-22T10:00:01.000Z :carol!c@h JOIN #test")).remove(0).1;
        assert!(join.msgid.as_deref().is_some_and(crate::msgid::is_made_up));
    }

    #[test]
    fn with_chathistory_nothing_is_made_up() {
        let mut s = historied("", 50, Book::default());
        let l = lines(&feed(&mut s, "@time=2026-10-22T10:00:00.250Z :bob!b@h PRIVMSG #test :hi")).remove(0).1;
        assert_eq!(l.msgid, None);
    }

    /// ZNC's replay of `said` (one buffer, #test) to a session that never
    /// saw it live: one that did leaves its copy out.
    fn replayed_elsewhere(said: &str) -> Vec<Output> {
        let (mut s, _) = zncd(Book::default());
        feed(&mut s, ":irc.znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, &format!("@batch=p;{said}"));
        feed(&mut s, ":irc.znc.in BATCH -p")
    }

    #[test]
    fn a_live_line_and_its_replay_are_one_line() {
        let (mut s, _) = zncd(Book::default());
        let live = feed(&mut s, "@time=2026-10-22T10:01:00.123Z :bob!b@h PRIVMSG #test :same");
        let replay = replayed_elsewhere("time=2026-10-22T10:01:00.123Z :bob!b@h PRIVMSG #test :same");
        assert_eq!(lines(&live)[0].1.msgid, histories(&replay)[0].1[0].msgid);
        let mut store = crate::store::Store::new(["net".to_owned()]);
        for o in live.into_iter().chain(replay) {
            if let Output::Event(e) = o {
                store.apply(e);
            }
        }
        let b = store.buffer_ix(0, &Target::Channel("#test".into()));
        assert_eq!(store.networks[0].buffers[b].lines.iter().filter(|l| l.text == "same").count(), 1);
    }

    /// Ruling Q1: ZNC passes the server's msgid on a live line, but its
    /// replay carries none (Facts row 6). On a playback network the
    /// made-up id always wins, so both copies get one key.
    #[test]
    fn on_znc_the_recorded_live_line_and_its_replay_are_one_line() {
        let at = recorded_at();
        let (mut s, _) = zncd_at(&format!("{ZNC} echo-message"), Book::default(), at);
        let live: Vec<Output> = recorded(include_str!("../tests/data/znc-1.10.3-live.txt")).flat_map(|l| s.handle(Message::parse(l).unwrap(), at)).collect();
        let id = lines(&live)[0].1.msgid.clone().expect("an id");
        assert!(crate::msgid::is_made_up(&id), "the server's msgid was kept: {id}");
        let play = include_str!("../tests/data/znc-1.10.3-play-after-live.txt");
        // Where it was shown live, its replayed copy is left out.
        let again: Vec<Output> = recorded(play).flat_map(|l| s.handle(Message::parse(l).unwrap(), at)).collect();
        assert!(histories(&again).iter().any(|(_, l, _)| !l.is_empty()), "the replay showed nothing at all: {again:?}");
        assert!(histories(&again).iter().flat_map(|(_, l, _)| l).all(|l| l.text != "fact live"), "{again:?}");
        // Elsewhere, the replayed copy has the live one's made-up id.
        let (mut s, _) = zncd_at(&format!("{ZNC} echo-message"), Book::default(), at);
        let replay: Vec<Output> = recorded(play).flat_map(|l| s.handle(Message::parse(l).unwrap(), at)).collect();
        let replayed: Vec<Line> = histories(&replay).into_iter().flat_map(|(_, l, _)| l).collect();
        assert!(replayed.iter().all(|l| l.msgid.as_deref().is_some_and(crate::msgid::is_made_up)), "{replayed:?}");
        assert_eq!(replayed.iter().find(|l| l.text == "fact live").and_then(|l| l.msgid.clone()), Some(id));
        let mut store = crate::store::Store::new(["net".to_owned()]);
        for o in live.into_iter().chain(replay) {
            if let Output::Event(e) = o {
                store.apply(e);
            }
        }
        let b = store.buffer_ix(0, &Target::Channel("#test".into()));
        assert_eq!(store.networks[0].buffers[b].lines.iter().filter(|l| l.text == "fact live").count(), 1);
    }

    /// Every stamping site, not just `on_message` and `on_join`: a live
    /// event or action and its copy in ZNC's replay get one made-up id.
    #[test]
    fn a_live_event_or_action_and_its_replay_are_one_line() {
        for (i, (said, kind)) in [
            (":bob!b@h PART #test :bye", LineKind::Part),
            (":bob!b@h QUIT :gone", LineKind::Quit),
            (":bob!b@h NICK bobby", LineKind::Nick),
            (":bob!b@h TOPIC #test :new topic", LineKind::Topic),
            (":bob!b@h PRIVMSG #test :\x01ACTION waves\x01", LineKind::Action),
        ]
        .into_iter()
        .enumerate()
        {
            let (mut s, _) = zncd(Book::default());
            s.cfg.reconnect_joins = true;
            feed(&mut s, OUR_JOIN);
            feed(&mut s, "@time=2026-10-22T10:00:00.000Z :bob!b@h JOIN #test");
            let time = format!("time=2026-10-22T10:01:0{i}.123Z");
            let live = lines(&feed(&mut s, &format!("@{time} {said}")));
            let [(Target::Channel(_), live)] = live.as_slice() else { panic!("{said}: {live:?}") };
            assert_eq!(live.kind, kind, "{said}");
            feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
            feed(&mut s, &format!("@batch=p;{time} {said}"));
            let again = histories(&feed(&mut s, ":znc.in BATCH -p"));
            assert!(matches!(again.as_slice(), [(_, l, _)] if l.is_empty()), "{said}: shown again: {again:?}");
            let (mut s, _) = zncd(Book::default());
            s.cfg.reconnect_joins = true;
            feed(&mut s, OUR_JOIN);
            feed(&mut s, "@time=2026-10-22T10:00:00.000Z :bob!b@h JOIN #test");
            feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
            feed(&mut s, &format!("@batch=p;{time} {said}"));
            let replay = histories(&feed(&mut s, ":znc.in BATCH -p"));
            let [(_, replayed, _)] = replay.as_slice() else { panic!("{said}: {replay:?}") };
            let [replayed] = replayed.as_slice() else { panic!("{said}: {replayed:?}") };
            assert!(live.msgid.as_deref().is_some_and(crate::msgid::is_made_up), "{said}: {live:?}");
            assert_eq!((replayed.kind, &replayed.text, &replayed.msgid), (live.kind, &live.text, &live.msgid), "{said}");
        }
    }

    #[test]
    fn the_next_play_starts_at_the_newest_line_shown() {
        let (mut s, _) = zncd(Book::default());
        played(&mut s);
        feed(&mut s, "@time=2026-10-22T10:05:30.500Z :bob!b@h PRIVMSG #test :last");
        let (_, out) = zncd(s.take_book());
        assert_eq!(plays(&out), ["PRIVMSG *playback :PLAY * 1792663530"]);
    }

    #[test]
    fn made_up_ids_are_never_sent() {
        let ask = Output::Send(Message::new("CHATHISTORY", ["AFTER", "#test", "msgid=hirc:0123456789abcdef", "5"]));
        assert!(!safe_to_send(&[ask]));
        let mark = Output::Send(Message::new("MARKREAD", ["#test", "msgid=hirc:0123456789abcdef"]));
        assert!(!safe_to_send(&[mark]));
        let tagged = Output::Send(Message { tags: vec![("+draft/reply".into(), Some("hirc:0123456789abcdef".into()))], ..Message::new("TAGMSG", ["#test"]) });
        assert!(!safe_to_send(&[tagged]));
        // Someone saying the words is not an id.
        assert!(safe_to_send(&[Output::Send(Message::new("PRIVMSG", ["#test", "msgid=hirc:0123456789abcdef"]))]));
        // A server's own id is fine.
        assert!(safe_to_send(&[Output::Send(Message::new("CHATHISTORY", ["AFTER", "#test", "msgid=m1", "5"]))]));
        // A book holding a made-up id asks by time instead.
        let mut book = Book::default();
        book.note("#test", false, &[Line { msgid: Some("hirc:0123456789abcdef".into()), time: "2026-10-22T10:00:00Z".parse().unwrap(), ..local_line() }]);
        let mut s = historied("", 50, book);
        assert_eq!(asked(&feed(&mut s, OUR_JOIN)).0, "CHATHISTORY AFTER #test timestamp=2026-10-22T10:00:00.000Z 20");
    }

    #[test]
    fn a_znc_replay_is_kept_as_one_run_and_live_lines_follow_it() {
        let (s, _) = zncd(Book::default());
        let mut s = s.keeping();
        feed(&mut s, ":irc.znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:01:00.000Z :bob!b@h PRIVMSG #test :r1");
        feed(&mut s, "@batch=p;time=2026-10-22T10:02:00.000Z :bob!b@h PRIVMSG #test :r2");
        feed(&mut s, ":irc.znc.in BATCH -p");
        let kept = s.kept();
        let [run] = kept.as_slice() else { panic!("{kept:?}") };
        assert_eq!(texts(&run.lines), ["r1", "r2"]);
        assert_eq!((&run.below, &run.above), (&Below::Breaks, &Above::Leave));
        let r2 = run.lines[1].msgid.clone().expect("made up");
        feed(&mut s, "@time=2026-10-22T10:03:00.000Z :bob!b@h PRIVMSG #test :live");
        assert_eq!(s.kept()[0].below, Below::Joins(r2));
    }

    #[test]
    fn loose_replayed_lines_follow_on_from_each_other() {
        let (s, _) = zncd_with("server-time znc.in/playback", Book::default());
        let mut s = s.keeping();
        feed(&mut s, ":***!znc@znc.in PRIVMSG #test :Buffer Playback...");
        feed(&mut s, "@time=2026-10-22T10:01:00.000Z :bob!b@h PRIVMSG #test :l1");
        feed(&mut s, "@time=2026-10-22T10:02:00.000Z :bob!b@h PRIVMSG #test :l2");
        let kept = s.kept();
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[0].below, Below::Breaks);
        assert_eq!(kept[1].below, Below::Joins(kept[0].lines[0].msgid.clone().unwrap()));
    }

    /// What IRCCloud's bouncer ACKed in the user's wire log (2026-11-02):
    /// batch, but no chathistory and no playback.
    const IRCCLOUD: &str = "server-time echo-message cap-notify batch away-notify labeled-response znc.in/self-message";

    /// Registered through IRCCloud's bouncer, its replay on (a client id in
    /// the password) or not, the end of the MOTD at `at`. Gives back what
    /// that end sent too.
    fn irccloud_sent(self_replays: bool, at: DateTime<Utc>) -> (Session, Vec<Output>) {
        let mut s = Session::new("net", SessionConfig { self_replays, ..cfg() });
        s.start();
        for l in [
            format!(":bnc.irccloud.com CAP * LS :{IRCCLOUD}"),
            format!(":bnc.irccloud.com CAP * ACK :{IRCCLOUD}"),
            ":irc.example 001 alice :Welcome".to_owned(),
            ":irc.example 005 alice CHANTYPES=# :are supported".to_owned(),
        ] {
            s.handle(Message::parse(&l).unwrap(), at);
        }
        let out = s.handle(Message::parse(":irc.example 376 alice :End of /MOTD").unwrap(), at);
        (s, out)
    }

    fn irccloud_at(self_replays: bool, at: DateTime<Utc>) -> Session {
        irccloud_sent(self_replays, at).0
    }

    pub(crate) fn irccloud(self_replays: bool) -> Session {
        irccloud_at(self_replays, now())
    }

    #[test]
    fn irccloud_s_replay_is_history_by_its_time_alone() {
        let (s, out) = irccloud_sent(true, now());
        // Nothing is asked for: IRCCloud replays by itself.
        assert!(plays(&out).is_empty(), "{out:?}");
        let mut s = s.keeping();
        // Unbatched, though batch is on, and from before we attached.
        for (at, text) in [("2026-10-22T11:00:00.000Z", "missed 1"), ("2026-10-22T11:30:00.000Z", "missed 2")] {
            let out = feed(&mut s, &format!("@time={at} :bob!b@h PRIVMSG #test :{text}"));
            assert!(lines(&out).is_empty(), "history is not news: {out:?}");
            let got = histories(&out);
            assert_eq!(got.iter().flat_map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), [text]);
            assert!(got[0].1[0].replayed && got[0].1[0].msgid.as_deref().is_some_and(|m| m.starts_with("hirc:")));
        }
        // Kept, one run after another, from a break.
        let kept = s.kept();
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[0].below, Below::Breaks);
        let missed2 = kept[1].lines[0].msgid.clone().unwrap();
        assert_eq!(kept[1].below, Below::Joins(kept[0].lines[0].msgid.clone().unwrap()));
        // After we attached: news, following on from the replay.
        let out = feed(&mut s, "@time=2026-10-22T12:00:01.000Z :bob!b@h PRIVMSG #test :live");
        assert_eq!(lines(&out).len(), 1, "{out:?}");
        assert_eq!(s.kept()[0].below, Below::Joins(missed2));
    }

    #[test]
    fn without_a_client_id_irccloud_s_old_lines_are_news() {
        // No id, no replay: a line timed in the past is a clock off, not history.
        let mut s = irccloud(false);
        let out = feed(&mut s, "@time=2026-10-22T11:00:00.000Z :bob!b@h PRIVMSG #test :live");
        assert_eq!(lines(&out).len(), 1, "{out:?}");
    }

    #[test]
    fn irccloud_s_replay_of_a_line_seen_live_gets_its_id() {
        let line = "@time=2026-10-22T12:00:01.000Z :bob!b@h PRIVMSG #test :seen";
        let live = feed(&mut irccloud(true), line);
        let id = lines(&live)[0].1.msgid.clone();
        assert!(id.is_some());
        // Replayed on a later attach: the same made-up id, so it is one line.
        let mut s = irccloud_at(true, "2026-10-22T13:00:00Z".parse().unwrap());
        let got = histories(&feed(&mut s, line));
        assert_eq!(got[0].1[0].msgid, id);
    }

    #[test]
    fn irccloud_s_replay_of_a_services_query_opens_nothing() {
        let mut s = irccloud(true).keeping();
        let out = feed(&mut s, "@time=2026-10-22T11:00:00.000Z :NickServ!s@services NOTICE alice :You are now identified");
        assert!(silent(&out), "{out:?}");
        assert!(s.kept().is_empty());
    }

    #[test]
    fn a_services_replay_is_never_kept() {
        let mut book = Book::default();
        book.open("NickServ", true);
        let (s, _) = zncd(book);
        let mut s = s.keeping();
        feed(&mut s, ":irc.znc.in BATCH +n znc.in/playback NickServ");
        feed(&mut s, "@batch=n;time=2026-10-22T10:01:00.000Z :NickServ!s@services NOTICE alice :IDENTIFY ok");
        let shown = feed(&mut s, ":irc.znc.in BATCH -n");
        assert_eq!(histories(&shown).len(), 1, "shown in the open window");
        // But never cached.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let cache = cache::Shared::open(&path).unwrap();
        for e in s.kept() {
            cache.write(e);
        }
        assert!(cache.flush());
        let rows: i64 = rusqlite::Connection::open(&path).unwrap().query_row("SELECT count(*) FROM lines", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0);
    }

    /// A line the cache can't keep is a hole. A replay after it never
    /// fills it: the next live line still starts a break.
    #[test]
    fn a_replay_never_fills_a_hole() {
        let (s, _) = zncd(Book::default());
        let mut s = s.keeping();
        // Untimed: no made-up id, so the cache can't keep it.
        feed(&mut s, ":bob!b@h PRIVMSG #test :untimed");
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:01:00.000Z :bob!b@h PRIVMSG #test :r1");
        feed(&mut s, ":znc.in BATCH -p");
        // More of the replay still follows on from it.
        feed(&mut s, ":znc.in BATCH +q znc.in/playback #test");
        feed(&mut s, "@batch=q;time=2026-10-22T10:02:00.000Z :bob!b@h PRIVMSG #test :r2");
        feed(&mut s, ":znc.in BATCH -q");
        feed(&mut s, "@time=2026-10-22T10:03:00.000Z :bob!b@h PRIVMSG #test :live");
        let kept = s.kept();
        let [r1, r2, live] = kept.as_slice() else { panic!("{kept:?}") };
        assert_eq!((texts(&r1.lines), &r1.below), (vec!["r1"], &Below::Breaks));
        assert_eq!((texts(&r2.lines), &r2.below), (vec!["r2"], &Below::Joins(r1.lines[0].msgid.clone().unwrap())));
        assert_eq!((texts(&live.lines), &live.below), (vec!["live"], &Below::Breaks));
    }

    /// Pages before what is shown say so, so the store puts them before
    /// the lines they tie with in time. Others don't.
    #[test]
    fn only_pages_before_what_is_shown_are_older() {
        let older = |out: &[Output]| -> Vec<bool> {
            out.iter()
                .filter_map(|o| match o {
                    Output::Event(Event::History { lines, older, .. }) if !lines.is_empty() => Some(*older),
                    _ => None,
                })
                .collect()
        };
        let (mut s, _) = zncd(Book::default());
        feed(&mut s, ":znc.in BATCH +p znc.in/playback #test");
        feed(&mut s, "@batch=p;time=2026-10-22T10:01:00.000Z :bob!b@h PRIVMSG #test :r1");
        assert_eq!(older(&feed(&mut s, ":znc.in BATCH -p")), [false]);
        let cached = s.cached("#test", vec![Line { msgid: Some("c1".into()), ..local_line() }]);
        assert_eq!(older(&cached), [true]);
    }

    /// A session through soju 0.11.1, as it attached (its caps, its 005s,
    /// no MOTD), with `book` held from before and nothing in flight.
    fn sojud(book: Book) -> Session {
        sojud_paged(book, 20)
    }

    /// `sojud`, asking for pages of `page` lines.
    fn sojud_paged(book: Book, page: usize) -> Session {
        sojud_with(SessionConfig { history_page: Some(page), ..cfg() }, book)
    }

    /// `sojud`, with `config`.
    fn sojud_with(config: SessionConfig, book: Book) -> Session {
        let mut s = Session::new("soju", config).with_book(book);
        s.start();
        let out: Vec<Output> = recorded(include_str!("../tests/data/soju-0.11.1-attach.txt"))
            .take_while(|l| !l.contains(" JOIN "))
            .flat_map(|l| s.handle(Message::parse(l).unwrap(), now()))
            .collect();
        // The TARGETS asked for at registration, answered with nothing.
        if let Some(label) = out.iter().find_map(|o| match o {
            Output::Send(m) if m.command == "CHATHISTORY" => m.tag("label").map(str::to_owned),
            _ => None,
        }) {
            feed(&mut s, &format!("@label={label} :localhost ACK"));
        }
        s
    }

    /// soju's `AFTER` exchanges: by msgid (refused), then by time. Lines
    /// other than ours, and the anchor we sent (its msgid and time).
    fn soju_after() -> (Vec<&'static str>, String, DateTime<Utc>) {
        let text = include_str!("../tests/data/soju-0.11.1-after.txt");
        let sent: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("> ")).collect();
        let id = sent[0].split_whitespace().find_map(|p| p.strip_prefix("msgid=")).unwrap().to_owned();
        let at = sent[1].split_whitespace().find_map(|p| p.strip_prefix("timestamp=")).unwrap().parse().unwrap();
        (recorded(text).collect(), id, at)
    }

    /// The lines of soju's answer to `@label=<label>`, relabelled `ours`.
    fn soju_answer(lines: &[&str], label: &str, ours: &str) -> Vec<String> {
        let start = format!("@label={label} ");
        let i = lines.iter().position(|l| l.starts_with(&start)).unwrap();
        let first = lines[i].replacen(&start, &format!("@label={ours} "), 1);
        std::iter::once(first).chain(lines[i + 1..].iter().take_while(|l| !l.starts_with("@label=")).map(|l| (*l).to_owned())).collect()
    }

    #[test]
    fn a_server_that_takes_only_timestamps_is_asked_by_time() {
        let (lines, id, at) = soju_after();
        let mut book = Book::default();
        book.note("#test", false, &[Line { msgid: Some(id), time: at, ..local_line() }]);
        let mut s = sojud(book);
        // `MSGREFTYPES=timestamp`: soju's msgid is never sent as an anchor
        // (the time is a millisecond early, for a burst in that one).
        let (wire, label) = asked(&feed(&mut s, ":alice!alice@127.0.0.1 JOIN #test"));
        assert_eq!(wire, format!("CHATHISTORY AFTER #test {} 20", timestamp(at - TimeDelta::milliseconds(1))));
        // Its answer, in a labeled-response batch without a source.
        let out: Vec<Output> = soju_answer(&lines, "t", &label).iter().flat_map(|l| feed(&mut s, l)).collect();
        let got = histories(&out);
        assert_eq!(got.len(), 1, "{out:?}");
        assert_eq!(texts(&got[0].1), ["fact 2", "fact 3"]);
        assert!(got[0].1.iter().all(|l| l.replayed && l.msgid.is_some()));
    }

    #[test]
    fn a_server_without_msgreftypes_or_with_msgid_in_it_is_asked_by_msgid() {
        for extra in ["", "MSGREFTYPES=msgid,timestamp"] {
            let mut book = Book::default();
            book.note("#test", false, &[Line { msgid: Some("m1".into()), time: "2026-10-22T10:00:00Z".parse().unwrap(), ..local_line() }]);
            let mut s = historied("", 50, book);
            feed(&mut s, &format!(":srv 005 alice {extra} :are supported"));
            let (wire, _) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
            assert_eq!(wire, "CHATHISTORY AFTER #test msgid=m1 20", "{extra:?}");
        }
    }

    #[test]
    fn soju_refusing_a_msgid_anchor_is_asked_again_by_time() {
        // soju's FAIL names the anchor where the target would be; the label
        // still finds the request.
        let (lines, id, at) = soju_after();
        let mut book = Book::default();
        book.note("#test", false, &[Line { msgid: Some(id.clone()), time: at, ..local_line() }]);
        let mut s = historied("", 50, book);
        let (wire, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        assert_eq!(wire, format!("CHATHISTORY AFTER #test msgid={id} 20"));
        let out: Vec<Output> = soju_answer(&lines, "m", &label).iter().flat_map(|l| feed(&mut s, l)).collect();
        let (wire, label) = asked(&out);
        assert_eq!(wire, format!("CHATHISTORY AFTER #test {} 20", timestamp(at)));
        let out: Vec<Output> = soju_answer(&lines, "t", &label).iter().flat_map(|l| feed(&mut s, l)).collect();
        assert_eq!(histories(&out).iter().map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), [["fact 2", "fact 3"]]);
    }

    #[test]
    fn a_gap_asked_by_time_keeps_the_lines_in_its_anchors_millisecond() {
        // soju stamps a burst with one millisecond, and its AFTER by time
        // is strict: from the newest line's time it would skip the rest.
        let text = include_str!("../tests/data/soju-0.11.1-same-ms.txt");
        let (asked_at, earlier) = {
            let mut q = text.lines().filter_map(|l| l.strip_prefix("> CHATHISTORY AFTER #test ")).map(|l| l.split(' ').next().unwrap().to_owned());
            (q.next().unwrap(), q.next().unwrap())
        };
        let held = Message::parse(text.lines().find(|l| l.ends_with(":burst 1")).unwrap()).unwrap();
        let mut book = Book::default();
        let (id, at) = (held.tag("msgid").unwrap().to_owned(), history::parse_timestamp(&asked_at).unwrap());
        book.note("#test", false, &[Line { msgid: Some(id), time: at, ..local_line() }]);
        let mut s = sojud(book);
        let (wire, label) = asked(&feed(&mut s, ":alice!alice@127.0.0.1 JOIN #test"));
        assert_eq!(wire, format!("CHATHISTORY AFTER #test {earlier} 20"));
        // soju's answer from a millisecond early: the held line, then the rest.
        let answer = text.lines().skip_while(|l| !(l.starts_with("> ") && l.contains(&earlier))).skip(1);
        let out: Vec<Output> = answer
            .take_while(|l| !l.contains(" PONG "))
            .map(|l| if l.starts_with("BATCH +") { format!("@label={label} {l}") } else { l.to_owned() })
            .flat_map(|l| feed(&mut s, &l))
            .collect();
        let got = histories(&out);
        assert_eq!(got.iter().map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), [["burst 2", "burst 3"]], "{out:?}");
        assert!(lines(&out).iter().all(|(_, l)| !l.text.starts_with("burst")), "nothing live: {out:?}");
    }

    #[test]
    fn a_page_asked_of_soju_is_never_past_its_chathistory_limit() {
        // soju says `CHATHISTORY=1000`, and FAILs a LATEST past it.
        let mut s = Session::new("soju", SessionConfig { history_page: Some(100_000), ..cfg() });
        s.start();
        for l in recorded(include_str!("../tests/data/soju-0.11.1-attach.txt")).take_while(|l| !l.contains(" JOIN ")) {
            feed(&mut s, l);
        }
        assert_eq!(s.isupport().chathistory, Some(1000));
        let out = feed(&mut s, ":alice!alice@127.0.0.1 JOIN #test");
        let latest: Vec<String> = sent(&out).into_iter().filter(|m| m.contains("CHATHISTORY LATEST #test")).collect();
        assert!(latest.len() == 1 && latest[0].ends_with(" * 1000"), "{out:?}");
    }

    #[test]
    fn soju_saying_no_marker_after_our_join_moves_no_marker() {
        // `MARKREAD #test *` comes unasked after the JOIN: "no marker set",
        // never a time, so the window's own marker stays where it is.
        let mut s = sojud(Book::default());
        let out: Vec<Output> = recorded(include_str!("../tests/data/soju-0.11.1-attach.txt"))
            .skip_while(|l| !l.contains(" JOIN "))
            .take_while(|l| !l.contains(" PONG "))
            .flat_map(|l| feed(&mut s, l))
            .collect();
        let markers: Vec<_> = out
            .iter()
            .filter_map(|o| match o {
                Output::Event(Event::ReadMarker { target, time, .. }) => Some((target.clone(), *time)),
                _ => None,
            })
            .collect();
        assert_eq!(markers, [(Target::Channel("#test".into()), None)]);
        assert!(sent(&out).iter().all(|m| !m.starts_with("MARKREAD #test timestamp=")), "{out:?}");
    }

    /// soju's pages through one millisecond's burst (`record_soju_facts`).
    const SOJU_PAGES: &str = include_str!("../tests/data/soju-0.11.1-same-ms-pages.txt");

    /// `burst <n>` as held from before, with soju's msgid and time.
    fn soju_burst(n: usize) -> Line {
        let m = Message::parse(SOJU_PAGES.lines().find(|l| l.ends_with(&format!(":burst {n}"))).unwrap()).unwrap();
        Line { msgid: m.tag("msgid").map(str::to_owned), time: m.tag("time").unwrap().parse().unwrap(), text: format!("burst {n}"), ..local_line() }
    }

    /// The burst's millisecond, moved by `ms`, as a CHATHISTORY bound.
    fn soju_bound(ms: i64) -> String {
        timestamp(soju_burst(1).time + TimeDelta::milliseconds(ms))
    }

    /// soju's answer to `> <cmd>`, its BATCH labelled `label`.
    fn soju_page(cmd: &str, label: &str) -> Vec<String> {
        let wanted = format!("> {cmd}");
        let i = SOJU_PAGES.lines().position(|l| l == wanted).unwrap_or_else(|| panic!("{cmd} not recorded"));
        SOJU_PAGES
            .lines()
            .skip(i + 1)
            .take_while(|l| !l.contains(" PONG "))
            .map(|l| if l.starts_with("BATCH +") { format!("@label={label} {l}") } else { l.to_owned() })
            .collect()
    }

    fn feed_all(s: &mut Session, lines: &[String]) -> Vec<Output> {
        lines.iter().flat_map(|l| feed(s, l)).collect()
    }

    /// Joined `#test`, with the gap since `held` asked for and answered
    /// with nothing new (an ACK), so only what comes next is in flight.
    fn soju_joined(held: &[Line], page: usize) -> Session {
        let mut book = Book::default();
        book.note("#test", false, held);
        let mut s = sojud_paged(book, page).keeping();
        let (_, label) = asked(&feed(&mut s, ":alice!alice@127.0.0.1 JOIN #test"));
        feed(&mut s, &format!("@label={label} :localhost ACK"));
        s.kept();
        s
    }

    #[test]
    fn scrolling_up_by_time_keeps_the_lines_in_the_oldest_lines_millisecond() {
        // Oldest held: burst 2. soju's BEFORE by time is strict, so from
        // its own time burst 1 would never come.
        let mut s = soju_joined(&[soju_burst(2), soju_burst(3)], 100);
        let (wire, label) = asked(&older(&mut s, "#test"));
        assert_eq!(wire, format!("CHATHISTORY BEFORE #test {} 100", soju_bound(1)));
        let out = feed_all(&mut s, &soju_page(&wire, &label));
        assert_eq!(
            histories(&out).iter().map(|(_, l, start)| (texts(l), *start)).collect::<Vec<_>>(),
            [(vec!["fact 1", "fact 2", "fact 3", "burst 1"], false)]
        );
        // The run meets burst 2 exactly: the repeats are cut, not kept.
        let kept = s.kept();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].above, Above::Joins(soju_burst(2).msgid.unwrap()));
        assert_eq!(texts(&kept[0].lines), ["fact 1", "fact 2", "fact 3", "burst 1"]);
    }

    #[test]
    fn a_scroll_up_that_brings_only_the_held_line_is_the_start_of_history() {
        // soju's page from a millisecond past fact 1 (the first line it
        // has) holds fact 1 alone: nothing older, the start.
        let fact1 = Message::parse(SOJU_PAGES.lines().find(|l| l.ends_with(":fact 1")).unwrap()).unwrap();
        let held = Line { msgid: fact1.tag("msgid").map(str::to_owned), time: fact1.tag("time").unwrap().parse().unwrap(), ..local_line() };
        let mut s = soju_joined(std::slice::from_ref(&held), 100);
        let (wire, label) = asked(&older(&mut s, "#test"));
        assert_eq!(wire, format!("CHATHISTORY BEFORE #test {} 100", timestamp(held.time + TimeDelta::milliseconds(1))));
        let first = soju_page(&format!("CHATHISTORY BEFORE #test {} 100", soju_bound(1)), &label);
        let only: Vec<String> = first.iter().filter(|l| l.starts_with("@label=") || l.starts_with("BATCH -") || l.ends_with(":fact 1")).cloned().collect();
        assert_eq!(only.len(), 3, "{only:?}");
        let out = feed_all(&mut s, &only);
        assert!(histories(&out).iter().all(|(_, l, _)| l.is_empty()), "{out:?}");
        assert!(out.iter().any(|o| matches!(o, Output::CacheOlder(_))) || histories(&out).iter().any(|(_, _, start)| *start), "the start: {out:?}");
        assert!(s.server_ended("#test"));
    }

    #[test]
    fn a_page_up_inside_one_millisecond_is_asked_again_strictly_and_moves_on() {
        // Pages of 2 and a burst of 3: from a millisecond past burst 1,
        // soju gives burst 2 and 3 again, the same page every time.
        let mut s = soju_joined(&[soju_burst(1), soju_burst(2), soju_burst(3)], 2);
        let (wire, label) = asked(&older(&mut s, "#test"));
        assert_eq!(wire, format!("CHATHISTORY BEFORE #test {} 2", soju_bound(1)));
        let out = feed_all(&mut s, &soju_page(&wire, &label));
        assert!(histories(&out).is_empty(), "the repeats aren't shown: {out:?}");
        let (wire, label) = asked(&out);
        assert_eq!(wire, format!("CHATHISTORY BEFORE #test {} 2", soju_bound(0)));
        let out = feed_all(&mut s, &soju_page(&wire, &label));
        assert_eq!(histories(&out).iter().map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), [["fact 2", "fact 3"]]);
        // Asked strictly: what lies between is not claimed held.
        let kept = s.kept();
        assert_eq!(kept.iter().map(|e| e.above.clone()).collect::<Vec<_>>(), [Above::Breaks], "{kept:?}");
    }

    #[test]
    fn a_gap_inside_one_millisecond_is_asked_again_strictly_and_moves_on() {
        // Newest held: burst 3. Pages of 2: from a millisecond early, soju
        // gives burst 1 and 2, the same page every time.
        let mut book = Book::default();
        book.note("#test", false, &[soju_burst(1), soju_burst(2), soju_burst(3)]);
        let mut s = sojud_paged(book, 2).keeping();
        let (wire, label) = asked(&feed(&mut s, ":alice!alice@127.0.0.1 JOIN #test"));
        assert_eq!(wire, format!("CHATHISTORY AFTER #test {} 2", soju_bound(-1)));
        let out = feed_all(&mut s, &soju_page(&wire, &label));
        assert!(histories(&out).is_empty(), "the repeats aren't shown: {out:?}");
        let (wire, label) = asked(&out);
        assert_eq!(wire, format!("CHATHISTORY AFTER #test {} 2", soju_bound(0)));
        let out = feed_all(&mut s, &soju_page(&wire, &label));
        assert_eq!(histories(&out).iter().map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), [["after burst"]]);
        assert!(out.iter().any(|o| matches!(o, Output::Event(Event::Filled { .. }))), "the gap is closed: {out:?}");
        let kept = s.kept();
        assert_eq!(kept.iter().map(|e| e.below.clone()).collect::<Vec<_>>(), [Below::Breaks], "{kept:?}");
    }

    #[test]
    fn a_request_sent_by_msgid_is_still_retried_by_time_after_a_late_msgreftypes() {
        let (lines, id, at) = soju_after();
        let mut book = Book::default();
        book.note("#test", false, &[Line { msgid: Some(id.clone()), time: at, ..local_line() }]);
        let mut s = historied("", 50, book);
        let (wire, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        assert_eq!(wire, format!("CHATHISTORY AFTER #test msgid={id} 20"));
        // The token comes once the request is out (a later 005).
        feed(&mut s, ":srv 005 alice MSGREFTYPES=timestamp :are supported");
        let out = feed_all(&mut s, &soju_answer(&lines, "m", &label));
        let (wire, _) = asked(&out);
        assert_eq!(wire, format!("CHATHISTORY AFTER #test {} 20", timestamp(at)));
    }

    #[test]
    fn a_page_asked_by_time_is_cut_even_if_msgreftypes_goes_away() {
        let text = include_str!("../tests/data/soju-0.11.1-same-ms.txt");
        let held = Message::parse(text.lines().find(|l| l.ends_with(":burst 1")).unwrap()).unwrap();
        let mut book = Book::default();
        book.note("#test", false, &[Line { msgid: held.tag("msgid").map(str::to_owned), time: held.tag("time").unwrap().parse().unwrap(), ..local_line() }]);
        let mut s = sojud(book);
        let (wire, label) = asked(&feed(&mut s, ":alice!alice@127.0.0.1 JOIN #test"));
        let early = wire.split(' ').nth(3).unwrap().to_owned();
        feed(&mut s, ":localhost 005 * -MSGREFTYPES :are supported");
        let answer: Vec<String> = text
            .lines()
            .skip_while(|l| !(l.starts_with("> ") && l.contains(&early)))
            .skip(1)
            .take_while(|l| !l.contains(" PONG "))
            .map(|l| if l.starts_with("BATCH +") { format!("@label={label} {l}") } else { l.to_owned() })
            .collect();
        let out = feed_all(&mut s, &answer);
        assert_eq!(histories(&out).iter().map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), [["burst 2", "burst 3"]]);
    }

    #[test]
    fn a_fail_to_a_request_by_time_is_not_retried() {
        let (answers, id, at) = soju_after();
        let mut book = Book::default();
        book.note("#test", false, &[Line { msgid: Some(id), time: at, ..local_line() }]);
        let mut s = sojud(book);
        let (wire, label) = asked(&feed(&mut s, ":alice!alice@127.0.0.1 JOIN #test"));
        assert!(wire.contains(" timestamp="), "{wire}");
        // soju's FAIL shape, for this request.
        let out = feed_all(&mut s, &soju_answer(&answers, "m", &label));
        assert!(sent(&out).is_empty(), "{out:?}");
        assert_eq!(lines(&out).iter().filter(|(t, l)| *t == Target::Server && l.text.starts_with("Can't get history")).count(), 1, "{out:?}");
    }

    /// A held line as the cache has it from a ZNC era of the network: its
    /// id made up, not the server's.
    fn made_up_held(time: DateTime<Utc>) -> Line {
        let l = Line { time, text: "fact 1".into(), nick: Some("bob".into()), ..local_line() };
        Line { msgid: Some(crate::msgid::made_up(&Target::Channel("#test".into()), &l)), ..l }
    }

    #[test]
    fn a_gap_from_a_made_up_anchor_is_asked_strictly_and_claims_no_join() {
        // The cache came from ZNC (made-up ids); the network is now soju,
        // which takes only times. A millisecond early would re-add that
        // millisecond under soju's ids, so it is asked from the line's own
        // time. Strict, that may skip the rest of its millisecond: no join.
        let (lines, _, at) = soju_after();
        let mut book = Book::default();
        book.note("#test", false, &[made_up_held(at)]);
        let mut s = sojud(book).keeping();
        let (wire, label) = asked(&feed(&mut s, ":alice!alice@127.0.0.1 JOIN #test"));
        assert_eq!(wire, format!("CHATHISTORY AFTER #test {} 20", timestamp(at)));
        let out = feed_all(&mut s, &soju_answer(&lines, "t", &label));
        assert_eq!(histories(&out).iter().map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), [["fact 2", "fact 3"]]);
        let kept = s.kept();
        assert_eq!(kept.iter().map(|e| e.below.clone()).collect::<Vec<_>>(), [Below::Breaks], "{kept:?}");
        // The same through a server that takes msgids (Ergo): the made-up
        // id goes out as its time, strict, so again no join.
        let mut book = Book::default();
        book.note("#test", false, &[made_up_held(at)]);
        let mut s = historied("", 50, book).keeping();
        let (wire, label) = asked(&feed(&mut s, ":alice!a@h JOIN #test"));
        assert_eq!(wire, format!("CHATHISTORY AFTER #test {} 20", timestamp(at)));
        feed_all(&mut s, &soju_answer(&lines, "t", &label));
        let kept = s.kept();
        assert_eq!(kept.iter().map(|e| e.below.clone()).collect::<Vec<_>>(), [Below::Breaks], "{kept:?}");
    }

    #[test]
    fn a_page_up_from_a_made_up_anchor_is_asked_strictly_and_claims_no_join() {
        let mut s = soju_joined(&[made_up_held(soju_burst(2).time)], 2);
        let (wire, label) = asked(&older(&mut s, "#test"));
        assert_eq!(wire, format!("CHATHISTORY BEFORE #test {} 2", soju_bound(0)));
        let out = feed_all(&mut s, &soju_page(&wire, &label));
        // Not asked again: the made-up id is never looked for in the page.
        assert!(sent(&out).iter().all(|m| !m.starts_with("CHATHISTORY")), "{out:?}");
        assert_eq!(histories(&out).iter().map(|(_, l, _)| texts(l)).collect::<Vec<_>>(), [["fact 2", "fact 3"]]);
        let kept = s.kept();
        assert_eq!(kept.iter().map(|e| e.above.clone()).collect::<Vec<_>>(), [Above::Breaks], "{kept:?}");
    }

    #[test]
    fn a_plain_znc_replay_is_shown_but_never_cached() {
        // ZNC without its playback module (or with history off): ZNC's
        // own replay on attach, in its playback batches all the same.
        for chathistory in [true, false] {
            let mut s = Session::new("net", SessionConfig { chathistory, ..cfg() }).keeping();
            s.start();
            let at = recorded_at();
            let out: Vec<Output> =
                recorded(include_str!("../tests/data/znc-1.10.3-attach-without-playback.txt")).flat_map(|l| s.handle(Message::parse(l).unwrap(), at)).collect();
            let got = histories(&out);
            let shown: Vec<Vec<&str>> = got.iter().map(|(_, l, _)| texts(l)).collect();
            assert_eq!(shown, [vec!["fact 1", "fact 2", "fact 3", "fact live", "fact self"], vec!["fact dm"]], "{chathistory}");
            let kept = s.kept();
            assert!(kept.iter().all(|e| e.lines.iter().all(|l| !l.text.starts_with("fact"))), "{chathistory}: {kept:?}");
        }
    }

    #[test]
    fn a_password_said_to_bouncerserv_is_never_cached() {
        // soju's own service, with history on or off: its echo (with or
        // without a msgid) and its answer are kept nowhere.
        for chathistory in [true, false] {
            let mut s = sojud_with(SessionConfig { chathistory, ..cfg() }, Book::default()).keeping();
            for l in [
                "@time=2026-11-02T04:02:44.321Z;msgid=b1 :alice!alice@127.0.0.1 PRIVMSG BouncerServ :sasl set-plain alice soju-test-only",
                "@time=2026-11-02T04:02:44.322Z :alice!alice@127.0.0.1 PRIVMSG BouncerServ :user update -password soju-test-only",
                "@time=2026-11-02T04:02:44.323Z;msgid=b2 :BouncerServ!BouncerServ@BouncerServ NOTICE alice :updated SASL PLAIN credentials",
            ] {
                feed(&mut s, l);
            }
            let kept = s.kept();
            // Never the lines themselves: they hold the test password.
            assert!(kept.is_empty(), "{chathistory}: {} runs kept", kept.len());
        }
    }
}
