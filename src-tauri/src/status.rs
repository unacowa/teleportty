//! What the program in a pane says about itself: at rest, working, waiting
//! on the user, finished or failed. Two sources:
//!
//! - OSC 7501, the Program Status Protocol (revision 0.4):
//!   `OSC 7501 ; key=value : key=value … ST`, e.g.
//!   `state=blocked:kind=permission:msg=<base64 of one line of UTF-8>`.
//!   A pane keeps one record per `id` (none: the root record).
//! - OSC 9 ; 4 (ConEmu progress): `OSC 9 ; 4 ; st ; pr ST`, st 0 remove,
//!   1 value, 2 error, 3 indeterminate, 4 paused. Mapped to the root record,
//!   and no longer once the pane has sent an OSC 7501 report.
//!
//! Everything in a report is untrusted: the limits of the specification are
//! kept, a report that breaks one is dropped whole, and text is cut and
//! cleaned before it is shown. Nothing here is saved or shared.

use base64::Engine;

/// the whole sequence, with its introducer and terminator
const MAX_SEQUENCE: usize = 4096;
const MAX_KEY: usize = 16;
const MAX_MSG: (usize, usize) = (2732, 2048);
const MAX_TITLE: (usize, usize) = (256, 192);
const MAX_APP: usize = 32;
const MAX_ID: usize = 128;
const MAX_SEGMENT: usize = 32;
const MAX_DEPTH: usize = 8;
/// records kept per pane; past it the least recently updated one makes way
const MAX_RECORDS: usize = 64;
/// characters of a program's text that are shown
pub const MAX_SHOWN: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

impl State {
    /// Which one a tab or a pane shows when it has several: the higher one.
    pub fn urgency(self) -> u8 {
        match self {
            State::Blocked => 4,
            State::Error => 3,
            State::Done => 2,
            State::Working => 1,
            State::Idle => 0,
        }
    }

    /// A change into this state asks for the user (mark, notification).
    pub fn asks(self) -> bool {
        matches!(self, State::Blocked | State::Error | State::Done)
    }

    /// For the pages (CSS class, tab mark); idle shows nothing.
    pub fn name(self) -> &'static str {
        match self {
            State::Idle => "",
            State::Working => "working",
            State::Blocked => "blocked",
            State::Done => "done",
            State::Error => "error",
        }
    }
}

/// Why a program is blocked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    None,
    Permission,
    Question,
    Auth,
    /// OSC 9 ; 4 ; 4
    Paused,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Status {
    pub state: State,
    pub kind: Kind,
    /// 0 to 100, with working or blocked
    pub progress: Option<u8>,
    /// the program's one line (`msg`), cleaned and cut; may be empty
    pub text: String,
}

impl Status {
    fn new(state: State) -> Status {
        Status { state, kind: Kind::None, progress: None, text: String::new() }
    }

    /// The word shown for it; empty: nothing is shown (idle).
    pub fn word(&self) -> String {
        match (self.state, self.kind) {
            (State::Idle, _) => String::new(),
            (State::Working, _) => match self.progress {
                Some(p) => format!("working {p}%"),
                None => "working".into(),
            },
            (State::Blocked, Kind::Permission) => "needs permission".into(),
            (State::Blocked, Kind::Question) => "question".into(),
            (State::Blocked, Kind::Auth) => "needs login".into(),
            (State::Blocked, Kind::Paused) => "paused".into(),
            (State::Blocked, Kind::None) => "blocked".into(),
            (State::Done, _) => "done".into(),
            (State::Error, _) => "error".into(),
        }
    }
}

/// One OSC 7501 report.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Report {
    Set { id: String, status: Status },
    /// remove the record and everything beneath it; empty id: every record
    Clear { id: String },
}

/// Characters that show nothing and can reorder or hide text (direction
/// overrides and isolates, zero-width characters, tags, line separators).
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{00ad}' | '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}'
        | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

/// Text from a program, made safe to show outside the terminal: no control
/// or invisible formatting characters, at most `MAX_SHOWN` characters.
pub fn clean(text: &str) -> String {
    let kept: String = text.chars().filter(|c| !c.is_control() && !invisible(*c)).collect();
    let kept = kept.trim();
    if kept.chars().count() > MAX_SHOWN {
        kept.chars().take(MAX_SHOWN - 1).chain(['…']).collect()
    } else {
        kept.to_string()
    }
}

/// `msg` / `title`: base64 of UTF-8 (padding optional) within `max`
/// (encoded, decoded) bytes, and not a single control character.
fn free_text(value: &str, max: (usize, usize)) -> Option<String> {
    const B64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    if value.len() > max.0 {
        return None;
    }
    let text = String::from_utf8(B64.decode(value).ok()?).ok()?;
    (text.len() <= max.1 && !text.chars().any(char::is_control)).then_some(text)
}

fn id_ok(id: &str) -> bool {
    id.len() <= MAX_ID
        && id.split('/').count() <= MAX_DEPTH
        && id.split('/').all(|s| !s.is_empty() && s.len() <= MAX_SEGMENT)
}

/// The payload of an OSC 7501 report (what follows `7501;`). None: nothing
/// to do (no known state, or a report that is dropped whole). A malformed
/// pair is skipped, an unknown key ignored, of a repeated key the last wins.
pub fn parse_7501(data: &str) -> Option<Report> {
    // (introducer `ESC ] 7501 ;` and `ESC \`)
    if data.len() + 9 > MAX_SEQUENCE {
        return None;
    }
    let (mut state, mut id, mut kind, mut progress, mut msg) = (None, "", "", "", None);
    for pair in data.split(':') {
        let Some((key, value)) = pair.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() || key.len() > MAX_KEY || !key.bytes().all(|b| b.is_ascii_lowercase()) {
            continue;
        }
        if !value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b)) {
            continue;
        }
        match key {
            "state" => state = Some(value),
            "id" => id = value,
            "kind" => kind = value,
            "progress" => progress = value,
            "msg" => msg = Some(value),
            // not shown, but checked: a report over a limit is dropped whole
            "title" => {
                free_text(value, MAX_TITLE)?;
            }
            "app" if value.len() > MAX_APP => return None,
            _ => {}
        }
    }
    let state = match state? {
        "idle" => State::Idle,
        "working" => State::Working,
        "blocked" => State::Blocked,
        "done" => State::Done,
        "error" => State::Error,
        "clear" => return (id.is_empty() || id_ok(id)).then(|| Report::Clear { id: id.to_string() }),
        // a state added later must not read as one we know
        _ => return None,
    };
    if !id.is_empty() && !id_ok(id) {
        return None;
    }
    let text = match msg {
        Some(value) => clean(&free_text(value, MAX_MSG)?),
        None => String::new(),
    };
    let mut status = Status { text, ..Status::new(state) };
    if state == State::Blocked {
        status.kind = match kind {
            "permission" => Kind::Permission,
            "question" => Kind::Question,
            "auth" => Kind::Auth,
            _ => Kind::None,
        };
    }
    if matches!(state, State::Working | State::Blocked) {
        status.progress = progress.parse::<u8>().ok().filter(|p| *p <= 100);
    }
    Some(Report::Set { id: id.to_string(), status })
}

/// The payload of an OSC 9 that is a progress report (`4;st;pr`). None: not
/// one. Some(None): remove; Some(Some(_)): the root record it stands for.
pub fn parse_9_4(data: &str) -> Option<Option<Status>> {
    let mut parts = data.split(';');
    if parts.next()? != "4" {
        return None;
    }
    let st = parts.next()?.trim();
    let progress = parts.next().and_then(|p| p.trim().parse::<u8>().ok()).filter(|p| *p <= 100);
    Some(match st {
        "0" => None,
        "1" => Some(Status { progress, ..Status::new(State::Working) }),
        "2" => Some(Status::new(State::Error)),
        "3" => Some(Status::new(State::Working)),
        "4" => Some(Status { kind: Kind::Paused, progress, ..Status::new(State::Blocked) }),
        _ => return None,
    })
}

/// The records of one pane, least recently updated first.
#[derive(Default)]
pub struct Records {
    list: Vec<(String, Status)>,
    /// an OSC 7501 report was seen: OSC 9 ; 4 no longer counts
    pub reported: bool,
}

impl Records {
    pub fn apply(&mut self, report: Report) {
        self.reported = true;
        match report {
            Report::Clear { id } if id.is_empty() => self.list.clear(),
            Report::Clear { id } => {
                let beneath = format!("{id}/");
                self.list.retain(|(i, _)| *i != id && !i.starts_with(&beneath));
            }
            Report::Set { id, status } => self.set(id, Some(status)),
        }
    }

    /// OSC 9 ; 4: sets or removes the root record, unless OSC 7501 has the say.
    pub fn progress(&mut self, status: Option<Status>) {
        if !self.reported {
            self.set(String::new(), status);
        }
    }

    fn set(&mut self, id: String, status: Option<Status>) {
        self.list.retain(|(i, _)| *i != id);
        if let Some(status) = status {
            self.list.push((id, status));
            if self.list.len() > MAX_RECORDS {
                self.list.remove(0);
            }
        }
    }

    /// A new shell prompt (OSC 133 A): what was working or blocked is over.
    pub fn prompt(&mut self) {
        self.list.retain(|(_, s)| !matches!(s.state, State::Working | State::Blocked));
    }

    /// The user typed into the pane: what was finished or failed has been seen.
    pub fn typed(&mut self) {
        self.list.retain(|(_, s)| !matches!(s.state, State::Done | State::Error));
    }

    /// What the pane shows: its most urgent record (of equals, the latest).
    pub fn top(&self) -> Option<&Status> {
        self.list.iter().rev().map(|(_, s)| s).max_by(|a, b| {
            // (max_by gives the last of equals: turn that into the first, i.e. the latest)
            a.state.urgency().cmp(&b.state.urgency()).then(std::cmp::Ordering::Greater)
        })
    }
}

/// A pane that needs the user, for "go to the next one": (pane id, group,
/// position). Groups: 0 blocked, 1 error, 2 done and not yet seen, 3 a bell
/// or a notification; position: its place among the panes of the open windows.
pub type Need = (u32, u8, usize);

/// The group of a pane, if it needs the user. `marked`: it asked for
/// attention while its tab was not showing, and has not been seen since.
pub fn need_group(status: Option<&Status>, marked: bool) -> Option<u8> {
    match status.map(|s| s.state) {
        Some(State::Blocked) => Some(0),
        Some(State::Error) => Some(1),
        Some(State::Done) if marked => Some(2),
        _ if marked => Some(3),
        _ => None,
    }
}

/// Where "go to the next pane that needs you" goes: the first of `needs`
/// (in any order) after the one we are at, in the order (group, position);
/// past the last, the first again. `at`: where the last call went, if the
/// focus is still there, or the focused pane's own entry. (The pane just
/// visited may have left the list by being seen: that is why its place is
/// passed and not looked up.)
pub fn next_need(needs: &[Need], at: Option<Need>) -> Option<Need> {
    let key = |n: &Need| (n.1, n.2);
    let mut sorted: Vec<Need> = needs.to_vec();
    sorted.sort_by_key(key);
    let after = at.and_then(|at| sorted.iter().find(|n| key(n) > key(&at) && n.0 != at.0));
    after.or(sorted.first()).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(data: &str) -> Status {
        match parse_7501(data) {
            Some(Report::Set { status, .. }) => status,
            other => panic!("{data}: {other:?}"),
        }
    }

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    #[test]
    fn reports_of_the_specification() {
        let s = set("state=working:app=make:msg=QnVpbGRpbmcgZG9jcw==");
        assert_eq!((s.state, s.kind, s.progress, s.text.as_str()), (State::Working, Kind::None, None, "Building docs"));
        let s = set("state=blocked:kind=question:app=make:msg=T3ZlcndyaXRlIGNvbmZpZy50b21sPw==");
        assert_eq!((s.state, s.kind, s.text.as_str()), (State::Blocked, Kind::Question, "Overwrite config.toml?"));
        assert_eq!(s.word(), "question");
        assert_eq!(set("state=done:app=make:msg=RG9jcyBidWlsdA").text, "Docs built"); // padding is optional
        assert_eq!(parse_7501("state=clear"), Some(Report::Clear { id: String::new() }));
        assert_eq!(parse_7501("state=clear:id=build/test"), Some(Report::Clear { id: "build/test".into() }));
    }

    #[test]
    fn words() {
        assert_eq!(set("state=idle").word(), "");
        assert_eq!(set("state=working").word(), "working");
        assert_eq!(set("state=working:progress=40").word(), "working 40%");
        assert_eq!(set("state=working:progress=101").word(), "working"); // out of range: none
        assert_eq!(set("state=blocked:kind=permission").word(), "needs permission");
        assert_eq!(set("state=blocked:kind=auth").word(), "needs login");
        assert_eq!(set("state=blocked:kind=other").word(), "blocked"); // any other kind: none
        assert_eq!(set("state=blocked").word(), "blocked");
        assert_eq!(set("state=done:kind=permission").word(), "done"); // kind goes with blocked only
        assert_eq!(set("state=error").word(), "error");
    }

    #[test]
    fn pairs() {
        // whitespace around keys and values, a malformed pair, an unknown key, a repeated key
        let s = set(" state = working : nonsense : colour=red : Bad=1 : progress=1 : progress=7 ");
        assert_eq!((s.state, s.progress), (State::Working, Some(7)));
        // a value with a character outside the set is a malformed pair: no state is left
        assert_eq!(parse_7501("state=work ing"), None);
        // (a skipped pair leaves the rest of the report standing)
        assert_eq!(set("state=done:msg=@@@").text, "");
        // no state, an unknown state, the query
        assert_eq!(parse_7501("msg=QQ=="), None);
        assert_eq!(parse_7501("state=thinking"), None);
        assert_eq!(parse_7501("?"), None);
        assert_eq!(parse_7501(""), None);
    }

    #[test]
    fn dropped_whole() {
        // base64 that does not decode, bytes that are not UTF-8
        assert_eq!(parse_7501("state=done:msg=A"), None);
        assert_eq!(parse_7501("state=done:msg=_-_-"), None); // the URL alphabet is not base64 here
        assert_eq!(parse_7501("state=done:msg=/w=="), None);
        // a control character in the text: newline, tab, escape, a C1 control
        for text in ["two\nlines", "a\tb", "\x1b[31mred", "bell\x07", "c1\u{9b}"] {
            assert_eq!(parse_7501(&format!("state=done:msg={}", b64(text))), None, "{text:?}");
            assert_eq!(parse_7501(&format!("state=done:title={}", b64(text))), None, "{text:?}");
        }
        // over a limit: msg, title, app, id, the sequence
        assert!(parse_7501(&format!("state=done:msg={}", b64(&"x".repeat(2048)))).is_some());
        assert_eq!(parse_7501(&format!("state=done:msg={}", b64(&"x".repeat(2049)))), None);
        assert_eq!(parse_7501(&format!("state=done:title={}", b64(&"x".repeat(193)))), None);
        assert_eq!(parse_7501(&format!("state=done:app={}", "a".repeat(33))), None);
        assert_eq!(parse_7501(&format!("state=done:id={}", "a".repeat(33))), None);
        assert_eq!(parse_7501("state=done:id=1/2/3/4/5/6/7/8/9"), None);
        assert_eq!(parse_7501("state=done:id=a//b"), None);
        assert!(parse_7501("state=done:id=1/2/3/4/5/6/7/8").is_some());
        assert_eq!(parse_7501(&format!("state=done:{}", "x=1:".repeat(1100))), None);
    }

    #[test]
    fn text_is_cut_and_cleaned() {
        let s = set(&format!("state=blocked:msg={}", b64(&"y".repeat(2000))));
        assert_eq!(s.text.chars().count(), MAX_SHOWN);
        assert!(s.text.ends_with('…'));
        // direction overrides and zero-width characters are not shown
        let s = set(&format!("state=done:msg={}", b64("safe\u{202e}txt.exe\u{200b}\u{2066}!")));
        assert_eq!(s.text, "safetxt.exe!");
        assert_eq!(clean("  a\x1b[1mb\r\n"), "a[1mb");
    }

    #[test]
    fn conemu_progress() {
        let state = |d: &str| parse_9_4(d).map(|s| s.map(|s| (s.state, s.word())));
        assert_eq!(state("4;1;40"), Some(Some((State::Working, "working 40%".into()))));
        assert_eq!(state("4;3"), Some(Some((State::Working, "working".into()))));
        assert_eq!(state("4;2;10"), Some(Some((State::Error, "error".into()))));
        assert_eq!(state("4;4;50"), Some(Some((State::Blocked, "paused".into()))));
        assert_eq!(state("4;0"), Some(None));
        assert_eq!(state("4;0;0"), Some(None));
        // not progress reports: a message, other ConEmu commands, an unknown state
        assert_eq!(state("hello"), None);
        assert_eq!(state("2;text"), None);
        assert_eq!(state("4;9"), None);
        assert_eq!(state("4"), None);
    }

    #[test]
    fn most_urgent_first() {
        let order = [State::Blocked, State::Error, State::Done, State::Working, State::Idle];
        assert!(order.windows(2).all(|w| w[0].urgency() > w[1].urgency()));
        let mut r = Records::default();
        assert!(r.top().is_none());
        for data in ["state=working:id=a", "state=done:id=b", "state=idle"] {
            r.apply(parse_7501(data).unwrap());
        }
        assert_eq!(r.top().unwrap().state, State::Done);
        r.apply(parse_7501("state=blocked:kind=permission:id=a/x").unwrap());
        r.apply(parse_7501("state=blocked:kind=question:id=a/y").unwrap());
        assert_eq!(r.top().unwrap().kind, Kind::Question); // of equals, the latest
        r.apply(parse_7501("state=error:id=c").unwrap());
        assert_eq!(r.top().unwrap().state, State::Blocked);
        // a report replaces its record whole
        r.apply(parse_7501("state=working:id=a/y").unwrap());
        assert_eq!(r.top().unwrap().kind, Kind::Permission);
        // clearing a record takes what is beneath it, and nothing else
        r.apply(parse_7501("state=clear:id=a").unwrap());
        assert_eq!(r.top().unwrap().state, State::Error);
        r.typed();
        assert_eq!(r.top().unwrap().state, State::Idle);
        r.apply(parse_7501("state=clear").unwrap());
        assert!(r.top().is_none());
    }

    #[test]
    fn records_end() {
        let mut r = Records::default();
        for data in ["state=working:id=w", "state=blocked:id=b", "state=done:id=d", "state=error:id=e"] {
            r.apply(parse_7501(data).unwrap());
        }
        // a new prompt: working and blocked are over, done and error stay
        r.prompt();
        assert_eq!(r.list.iter().map(|(i, _)| i.as_str()).collect::<Vec<_>>(), ["d", "e"]);
        // no more than MAX_RECORDS: the least recently updated one makes way
        for n in 0..MAX_RECORDS + 5 {
            r.apply(parse_7501(&format!("state=working:id=n{n}")).unwrap());
        }
        assert_eq!(r.list.len(), MAX_RECORDS);
        assert_eq!(r.list[0].0, "n5");
    }

    #[test]
    fn progress_gives_way_to_reports() {
        let mut r = Records::default();
        r.progress(parse_9_4("4;1;10").unwrap());
        assert_eq!(r.top().unwrap().word(), "working 10%");
        r.progress(parse_9_4("4;4").unwrap());
        assert_eq!(r.top().unwrap().word(), "paused");
        r.progress(parse_9_4("4;0").unwrap());
        assert!(r.top().is_none());
        r.apply(parse_7501("state=blocked:kind=permission").unwrap());
        r.progress(parse_9_4("4;1;10").unwrap());
        r.progress(parse_9_4("4;0").unwrap());
        assert_eq!(r.top().unwrap().word(), "needs permission");
        // even after the records were cleared
        r.apply(parse_7501("state=clear").unwrap());
        r.progress(parse_9_4("4;2").unwrap());
        assert!(r.top().is_none());
    }

    #[test]
    fn who_needs_the_user() {
        let s = |data: &str| set(data);
        assert_eq!(need_group(Some(&s("state=blocked")), false), Some(0));
        assert_eq!(need_group(Some(&s("state=error")), true), Some(1));
        assert_eq!(need_group(Some(&s("state=done")), true), Some(2));
        assert_eq!(need_group(Some(&s("state=done")), false), None); // seen
        assert_eq!(need_group(Some(&s("state=working")), true), Some(3)); // it rang the bell
        assert_eq!(need_group(None, true), Some(3));
        assert_eq!(need_group(Some(&s("state=working")), false), None);
        assert_eq!(need_group(None, false), None);
    }

    #[test]
    fn next_pane_that_needs_the_user() {
        // panes 1..4 in tab order: bell, done, blocked, error
        let needs = [(1, 3, 0), (2, 2, 1), (3, 0, 2), (4, 1, 3)];
        assert_eq!(next_need(&[], None), None);
        // blocked, error, done, bell, and round again
        let mut at = None;
        let mut seen = Vec::new();
        for _ in 0..5 {
            at = next_need(&needs, at);
            seen.push(at.unwrap().0);
        }
        assert_eq!(seen, [3, 4, 2, 1, 3]);
        // the pane just visited has left the list (its mark went when it was seen)
        assert_eq!(next_need(&[(1, 3, 0), (3, 0, 2)], Some((2, 2, 1))), Some((1, 3, 0)));
        // the only one: stay
        assert_eq!(next_need(&[(3, 0, 2)], Some((3, 0, 2))), Some((3, 0, 2)));
        // two blocked panes: one after the other
        assert_eq!(next_need(&[(5, 0, 0), (6, 0, 1)], Some((5, 0, 0))), Some((6, 0, 1)));
        assert_eq!(next_need(&[(5, 0, 0), (6, 0, 1)], Some((6, 0, 1))), Some((5, 0, 0)));
    }
}
