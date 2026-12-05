//! Shared clipboard: the host end of the SPICE guest-agent protocol.
//!
//! `SERIALS_CLIPBOARD=1` adds a virtio-console device whose one port is named
//! `com.redhat.spice.0` (see `devices/virtio_console.rs`). A guest agent that
//! speaks the SPICE `vdagent` protocol (`vdservice` and `vdagent` on Windows,
//! `spice-vdagent` on Linux) opens that port, and this module is what it
//! talks to: the Mac's pasteboard on the other side.
//!
//! The protocol is "clipboard by demand". Whoever copies sends a GRAB naming
//! the formats on offer; nothing moves until the other side REQUESTs one and
//! gets it back in a CLIPBOARD message. So copying on the Mac sends a few
//! bytes, and the text crosses only when the guest pastes. A copy in the
//! guest is the other way round: the Mac asks for the text at once, because
//! the pasteboard has no way to ask the guest later.
//!
//! Only UTF-8 text is shared. The selection and grab-serial capabilities are
//! not announced, so those messages never carry the optional selection byte
//! or serial. Line endings follow the guest agent's announced preference
//! (CRLF for Windows) and the Mac side always sees LF.

use std::sync::Arc;
use std::time::Duration;

use crate::devices::virtio_console::Link;

const PROTOCOL: u32 = 1;
/// Chunk-header port numbers: the host ("client") and the guest ("server").
const PORT_CLIENT: u32 = 1;
const MESSAGE_CLIPBOARD: u32 = 4;
const MESSAGE_ANNOUNCE_CAPABILITIES: u32 = 6;
const MESSAGE_GRAB: u32 = 7;
const MESSAGE_REQUEST: u32 = 8;
const MESSAGE_RELEASE: u32 = 9;
const CAP_CLIPBOARD_BY_DEMAND: u32 = 4;
const CAP_CLIPBOARD_SELECTION: u32 = 5;
const CAP_CLIPBOARD_GRAB_SERIAL: u32 = 16;
/// What the host announces: what QEMU announces for the clipboard, which is
/// what the guest agents are exercised against.
const HOST_CAPS: u32 = (1 << CAP_CLIPBOARD_BY_DEMAND)
    | (1 << CAP_CLIPBOARD_SELECTION)
    | (1 << CAP_CLIPBOARD_GRAB_SERIAL);
const CAP_GUEST_LINEEND_CRLF: u32 = 8;
const TYPE_UTF8_TEXT: u32 = 1;

/// Payload bytes per chunk written to the guest.
const CHUNK: usize = 1024;
/// A chunk header claiming more than this is a broken stream.
const MAX_CHUNK: usize = 64 * 1024;
/// The largest clipboard text either way (the message header is 20 bytes).
const MAX_TEXT: usize = 16 << 20;
const MESSAGE_HEADER: usize = 20;

fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SERIALS_TRACE_CLIPBOARD").is_some())
}

/// The Mac side: the general pasteboard, as plain text.
pub trait Pasteboard {
    /// Changes whenever anything changes the pasteboard.
    fn change_count(&mut self) -> i64;
    fn text(&mut self) -> Option<String>;
    /// Replaces the contents; returns the resulting change count.
    fn set_text(&mut self, text: &str) -> i64;
}

/// The general pasteboard of the Mac the VMM runs on.
pub struct MacPasteboard;

impl Pasteboard for MacPasteboard {
    fn change_count(&mut self) -> i64 {
        serials_display::pasteboard::change_count()
    }

    fn text(&mut self) -> Option<String> {
        serials_display::pasteboard::text()
    }

    fn set_text(&mut self, text: &str) -> i64 {
        serials_display::pasteboard::set_text(text)
    }
}

pub struct Agent<P> {
    link: Arc<Link>,
    pasteboard: P,
    epoch: u64,
    /// The guest agent's capability word, once it has announced.
    guest_caps: Option<u32>,
    /// Bytes read from the port that do not yet make a whole chunk.
    stream: Vec<u8>,
    /// The message being put together from chunks.
    message: Vec<u8>,
    /// Bytes of an oversized message still to be thrown away.
    skip: usize,
    /// The pasteboard change last dealt with.
    seen_change: i64,
    /// A text REQUEST is outstanding.
    waiting_for_text: bool,
    /// The capabilities last announced to the guest.
    host_caps: u32,
    /// Where to read a replacement capability word (hex) from at each
    /// announcement: an experiment aid (`SERIALS_CLIPBOARD_CAPS_FILE`).
    caps_file: Option<std::path::PathBuf>,
    /// Whether the guest agent puts the selection byte in its clipboard
    /// messages, learned from the shape of what it sends. Until then, what the
    /// negotiated capabilities say. (Red Hat's Windows agent announces the
    /// capability, needs it announced to work at all, and sends plain
    /// messages anyway.)
    layout: Option<bool>,
    /// The serial of the host's next GRAB, and the highest the guest has used.
    grab_serial: u32,
    last_guest_serial: u32,
    /// Bytes were queued for the guest since the last [`Agent::step`] began.
    sent: bool,
}

impl<P: Pasteboard> Agent<P> {
    pub fn new(link: Arc<Link>, pasteboard: P) -> Self {
        Self {
            link,
            pasteboard,
            epoch: 0,
            guest_caps: None,
            stream: Vec::new(),
            message: Vec::new(),
            skip: 0,
            seen_change: -1,
            waiting_for_text: false,
            host_caps: HOST_CAPS,
            layout: None,
            caps_file: std::env::var_os("SERIALS_CLIPBOARD_CAPS_FILE").map(Into::into),
            grab_serial: 0,
            last_guest_serial: 0,
            sent: false,
        }
    }

    /// Does whatever is due: notices the guest opening or closing the port,
    /// handles what the guest sent, and offers the Mac's clipboard when it
    /// has changed. Returns whether anything was queued for the guest.
    pub fn step(&mut self) -> bool {
        self.sent = false;
        let (open, epoch) = self.link.status();
        if epoch != self.epoch {
            self.epoch = epoch;
            self.guest_caps = None;
            self.stream.clear();
            self.message.clear();
            self.skip = 0;
            self.waiting_for_text = false;
            self.last_guest_serial = 0;
            self.layout = None;
            // Offer whatever is on the pasteboard once the guest is ready.
            self.seen_change = -1;
            if open {
                self.announce(true);
            }
        }
        let data = self.link.take();
        if !data.is_empty() {
            self.feed(&data);
        }
        if open && self.sharing() {
            self.offer_pasteboard();
        }
        self.sent
    }

    /// Whether the guest agent can do clipboard by demand.
    fn sharing(&self) -> bool {
        self.guest_caps
            .is_some_and(|caps| caps & (1 << CAP_CLIPBOARD_BY_DEMAND) != 0)
    }

    fn guest_wants_crlf(&self) -> bool {
        self.guest_caps
            .is_some_and(|caps| caps & (1 << CAP_GUEST_LINEEND_CRLF) != 0)
    }

    /// Whether clipboard messages carry the selection byte: both sides
    /// announced the capability.
    fn selection(&self) -> bool {
        self.layout
            .unwrap_or_else(|| self.negotiated(CAP_CLIPBOARD_SELECTION))
    }

    /// Learns whether the guest uses the selection byte from a message whose
    /// shape settles it: a request or release has a fixed size, and a grab
    /// of one type without a selection is only four bytes.
    fn learn_layout(&mut self, kind: u32, body: &[u8]) {
        let with_selection = match (kind, body.len()) {
            (MESSAGE_REQUEST, 4) | (MESSAGE_RELEASE, 0) | (MESSAGE_GRAB, 4) => false,
            (MESSAGE_REQUEST, 8) | (MESSAGE_RELEASE, 4) => true,
            (MESSAGE_GRAB, _) if word(body, 0) == Some(0) => true,
            _ => return,
        };
        if self.layout != Some(with_selection) {
            if trace() {
                eprintln!("clipboard: guest agent uses selection byte: {with_selection}");
            }
            self.layout = Some(with_selection);
        }
    }

    /// Whether both sides announced capability `bit`.
    fn negotiated(&self, bit: u32) -> bool {
        self.guest_caps
            .is_some_and(|caps| caps & self.host_caps & (1 << bit) != 0)
    }

    /// Whether GRABs carry a serial.
    fn grab_serial_on(&self) -> bool {
        self.negotiated(CAP_CLIPBOARD_GRAB_SERIAL)
    }

    /// Sends a clipboard message: the selection byte (the clipboard proper,
    /// 0) in front of `body` when negotiated.
    fn send_clipboard(&mut self, kind: u32, body: &[u8]) {
        let mut full = Vec::with_capacity(4 + body.len());
        if self.selection() {
            full.extend([0u8; 4]);
        }
        full.extend(body);
        self.send(kind, &full);
    }

    /// The body of a received clipboard message without its selection byte;
    /// `None` for any selection but the clipboard.
    fn strip_selection<'a>(&self, body: &'a [u8]) -> Option<&'a [u8]> {
        if !self.selection() {
            return Some(body);
        }
        match body.split_first_chunk::<4>() {
            Some((header, rest)) if header[0] == 0 => Some(rest),
            _ => None,
        }
    }

    fn announce(&mut self, request: bool) {
        if request
            && let Some(caps) = self
                .caps_file
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .and_then(|text| u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok())
        {
            self.host_caps = caps;
        }
        let mut body = Vec::with_capacity(8);
        body.extend(u32::from(request).to_le_bytes());
        body.extend(self.host_caps.to_le_bytes());
        self.send(MESSAGE_ANNOUNCE_CAPABILITIES, &body);
    }

    /// Tells the guest the pasteboard has changed (a GRAB offering text), or
    /// that it no longer holds text.
    fn offer_pasteboard(&mut self) {
        let count = self.pasteboard.change_count();
        if count == self.seen_change {
            return;
        }
        self.seen_change = count;
        match self.pasteboard.text() {
            Some(text) if !text.is_empty() && text.len() <= MAX_TEXT => {
                let mut body = Vec::new();
                if self.grab_serial_on() {
                    self.grab_serial = self.grab_serial.wrapping_add(1);
                    body.extend(self.grab_serial.to_le_bytes());
                }
                body.extend(TYPE_UTF8_TEXT.to_le_bytes());
                self.send_clipboard(MESSAGE_GRAB, &body);
            }
            _ => self.send_clipboard(MESSAGE_RELEASE, &[]),
        }
    }

    /// Writes one message to the guest as chunks.
    fn send(&mut self, kind: u32, body: &[u8]) {
        if trace() {
            eprintln!(
                "clipboard: -> guest type {kind}, {} byte body {:02x?}",
                body.len(),
                &body[..body.len().min(24)]
            );
        }
        let mut message = Vec::with_capacity(MESSAGE_HEADER + body.len());
        message.extend(PROTOCOL.to_le_bytes());
        message.extend(kind.to_le_bytes());
        message.extend(0u64.to_le_bytes());
        message.extend((body.len() as u32).to_le_bytes());
        message.extend(body);
        let mut out = Vec::with_capacity(message.len() + message.len() / CHUNK * 8 + 8);
        for chunk in message.chunks(CHUNK) {
            out.extend(PORT_CLIENT.to_le_bytes());
            out.extend((chunk.len() as u32).to_le_bytes());
            out.extend(chunk);
        }
        if self.link.send(&out) {
            self.sent = true;
        }
    }

    /// Takes bytes from the port: chunks, which make up messages.
    fn feed(&mut self, bytes: &[u8]) {
        if trace() {
            eprintln!("clipboard: {} stream bytes from guest", bytes.len());
        }
        self.stream.extend(bytes);
        while self.stream.len() >= 8 {
            let size = u32::from_le_bytes([
                self.stream[4],
                self.stream[5],
                self.stream[6],
                self.stream[7],
            ]) as usize;
            if size > MAX_CHUNK {
                // The framing is lost and cannot be found again.
                self.stream.clear();
                self.message.clear();
                self.skip = 0;
                return;
            }
            if self.stream.len() < 8 + size {
                break;
            }
            let payload: Vec<u8> = self.stream.drain(..8 + size).skip(8).collect();
            self.add_to_message(&payload);
        }
    }

    fn add_to_message(&mut self, mut payload: &[u8]) {
        if self.skip > 0 {
            let dropped = self.skip.min(payload.len());
            self.skip -= dropped;
            payload = &payload[dropped..];
        }
        self.message.extend(payload);
        while self.message.len() >= MESSAGE_HEADER {
            let size = u32::from_le_bytes([
                self.message[16],
                self.message[17],
                self.message[18],
                self.message[19],
            ]) as usize;
            if size > MAX_TEXT + 64 {
                // Too big to hold: drop it as it arrives.
                self.skip = (MESSAGE_HEADER + size).saturating_sub(self.message.len());
                self.message.clear();
                return;
            }
            let total = MESSAGE_HEADER + size;
            if self.message.len() < total {
                return;
            }
            let kind = u32::from_le_bytes([
                self.message[4],
                self.message[5],
                self.message[6],
                self.message[7],
            ]);
            let body: Vec<u8> = self.message.drain(..total).skip(MESSAGE_HEADER).collect();
            self.handle(kind, &body);
        }
    }

    fn handle(&mut self, kind: u32, body: &[u8]) {
        if trace() {
            eprintln!(
                "clipboard: <- guest type {kind}, {} byte body {:02x?}",
                body.len(),
                &body[..body.len().min(24)]
            );
        }
        if self.sharing() {
            self.learn_layout(kind, body);
        }
        match kind {
            MESSAGE_ANNOUNCE_CAPABILITIES => {
                let request = word(body, 0).unwrap_or(0) != 0;
                self.guest_caps = Some(word(body, 4).unwrap_or(0));
                if request {
                    self.announce(false);
                }
                if !self.sharing() {
                    eprintln!("clipboard: the guest agent lacks clipboard-by-demand");
                }
            }
            _ if !self.sharing() => {}
            MESSAGE_GRAB => {
                let Some(mut body) = self.strip_selection(body) else {
                    return;
                };
                if self.grab_serial_on() {
                    let Some(serial) = word(body, 0) else {
                        return;
                    };
                    // A grab older than one already seen is stale.
                    if serial < self.last_guest_serial {
                        return;
                    }
                    self.last_guest_serial = serial;
                    body = &body[4..];
                }
                let offers_text = body
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take(16)
                    .any(|t| *t == TYPE_UTF8_TEXT.to_le_bytes());
                if offers_text {
                    self.waiting_for_text = true;
                    self.send_clipboard(MESSAGE_REQUEST, &TYPE_UTF8_TEXT.to_le_bytes());
                }
            }
            MESSAGE_CLIPBOARD => {
                if let Some(body) = self.strip_selection(body)
                    && word(body, 0) == Some(TYPE_UTF8_TEXT)
                    && self.waiting_for_text
                {
                    self.waiting_for_text = false;
                    self.receive_text(&body[4..]);
                }
            }
            MESSAGE_REQUEST => {
                if let Some(body) = self.strip_selection(body)
                    && word(body, 0) == Some(TYPE_UTF8_TEXT)
                {
                    self.send_text();
                }
            }
            MESSAGE_RELEASE if self.strip_selection(body).is_some() => {
                self.waiting_for_text = false;
            }
            _ => {}
        }
    }

    /// Puts text the guest copied on the Mac's pasteboard.
    fn receive_text(&mut self, data: &[u8]) {
        let end = data.iter().rposition(|&b| b != 0).map_or(0, |at| at + 1);
        let text = String::from_utf8_lossy(&data[..end]).replace("\r\n", "\n");
        if text.is_empty() || self.pasteboard.text().as_deref() == Some(text.as_str()) {
            return;
        }
        self.seen_change = self.pasteboard.set_text(&text);
    }

    /// Answers the guest's request for the Mac's text.
    fn send_text(&mut self) {
        let text = self.pasteboard.text().unwrap_or_default();
        let text = if text.len() > MAX_TEXT {
            String::new()
        } else if self.guest_wants_crlf() {
            text.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            text
        };
        let mut body = Vec::with_capacity(4 + text.len());
        body.extend(TYPE_UTF8_TEXT.to_le_bytes());
        body.extend(text.as_bytes());
        self.send_clipboard(MESSAGE_CLIPBOARD, &body);
    }
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes(field.try_into().ok()?))
}

/// Runs the agent on its own thread, waking the VM loop (through `wake`)
/// whenever it has queued something for the guest.
pub fn spawn<P: Pasteboard + Send + 'static>(
    link: Arc<Link>,
    pasteboard: P,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            let mut agent = Agent::new(Arc::clone(&link), pasteboard);
            loop {
                if agent.step() {
                    wake();
                }
                let (_, epoch) = link.status();
                // The pasteboard has no change notification, so look at it
                // often; a guest write or open wakes this at once.
                link.wait(Duration::from_millis(150), epoch);
            }
        })
        .map(drop)
        .unwrap_or_else(|e| eprintln!("clipboard: cannot start the agent thread: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct Board {
        text: Option<String>,
        count: i64,
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<Board>>);

    impl Fake {
        /// The user copies on the Mac.
        fn copy(&self, text: &str) {
            let mut board = self.0.borrow_mut();
            board.text = Some(text.into());
            board.count += 1;
        }
        fn text(&self) -> Option<String> {
            self.0.borrow().text.clone()
        }
    }

    impl Pasteboard for Fake {
        fn change_count(&mut self) -> i64 {
            self.0.borrow().count
        }
        fn text(&mut self) -> Option<String> {
            self.0.borrow().text.clone()
        }
        fn set_text(&mut self, text: &str) -> i64 {
            self.copy(text);
            self.0.borrow().count
        }
    }

    /// The guest agent's side of the port, driven through the link the
    /// device would feed.
    struct Guest {
        link: Arc<Link>,
        agent: Agent<Fake>,
        board: Fake,
    }

    /// Reads (type, body) messages out of chunked bytes.
    fn messages(bytes: &[u8]) -> Vec<(u32, Vec<u8>)> {
        let mut payload = Vec::new();
        let mut at = 0;
        while at + 8 <= bytes.len() {
            let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
            assert!(size <= CHUNK, "chunk too large");
            payload.extend(&bytes[at + 8..at + 8 + size]);
            at += 8 + size;
        }
        assert_eq!(at, bytes.len(), "whole chunks only");
        let mut out = Vec::new();
        let mut at = 0;
        while at + MESSAGE_HEADER <= payload.len() {
            assert_eq!(
                u32::from_le_bytes(payload[at..at + 4].try_into().unwrap()),
                PROTOCOL
            );
            let kind = u32::from_le_bytes(payload[at + 4..at + 8].try_into().unwrap());
            let size = u32::from_le_bytes(payload[at + 16..at + 20].try_into().unwrap()) as usize;
            out.push((kind, payload[at + 20..at + 20 + size].to_vec()));
            at += 20 + size;
        }
        assert_eq!(at, payload.len(), "whole messages only");
        out
    }

    fn frame(kind: u32, body: &[u8]) -> Vec<u8> {
        let mut message = Vec::new();
        message.extend(PROTOCOL.to_le_bytes());
        message.extend(kind.to_le_bytes());
        message.extend(0u64.to_le_bytes());
        message.extend((body.len() as u32).to_le_bytes());
        message.extend(body);
        let mut out = Vec::new();
        for chunk in message.chunks(CHUNK) {
            out.extend(2u32.to_le_bytes());
            out.extend((chunk.len() as u32).to_le_bytes());
            out.extend(chunk);
        }
        out
    }

    impl Guest {
        fn new() -> Self {
            let link = Link::new();
            let board = Fake::default();
            Self {
                agent: Agent::new(Arc::clone(&link), board.clone()),
                link,
                board,
            }
        }

        /// The guest opens the port and announces itself with `caps`.
        fn connect(&mut self, caps: u32) {
            self.link.test_open(true);
            self.agent.step();
            self.drain();
            self.say(
                MESSAGE_ANNOUNCE_CAPABILITIES,
                &[&0u32.to_le_bytes()[..], &caps.to_le_bytes()].concat(),
            );
        }

        fn say(&mut self, kind: u32, body: &[u8]) {
            self.link.test_from_guest(&frame(kind, body));
            self.agent.step();
        }

        /// Everything the host has sent since the last call, as messages.
        fn drain(&mut self) -> Vec<(u32, Vec<u8>)> {
            messages(&self.link.test_to_guest())
        }
    }

    const BY_DEMAND: u32 = 1 << CAP_CLIPBOARD_BY_DEMAND;

    #[test]
    fn on_connect_the_host_announces_and_answers_the_guests_announcement() {
        let mut guest = Guest::new();
        guest.link.test_open(true);
        guest.agent.step();
        let sent = guest.drain();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, MESSAGE_ANNOUNCE_CAPABILITIES);
        assert_eq!(word(&sent[0].1, 0), Some(1), "asks for the guest's");
        assert_eq!(word(&sent[0].1, 4), Some(HOST_CAPS));

        guest.say(
            MESSAGE_ANNOUNCE_CAPABILITIES,
            &[&1u32.to_le_bytes()[..], &BY_DEMAND.to_le_bytes()].concat(),
        );
        let reply = guest.drain();
        assert_eq!(reply[0].0, MESSAGE_ANNOUNCE_CAPABILITIES);
        assert_eq!(word(&reply[0].1, 0), Some(0), "an answer is not a request");
    }

    #[test]
    fn a_mac_copy_is_offered_then_sent_when_the_guest_asks() {
        let mut guest = Guest::new();
        guest.board.copy("from the mac");
        guest.connect(BY_DEMAND);
        let sent = guest.drain();
        // The pasteboard's existing text is offered once the guest is ready.
        assert_eq!(
            sent,
            [(MESSAGE_GRAB, TYPE_UTF8_TEXT.to_le_bytes().to_vec())]
        );
        guest.agent.step();
        assert!(guest.drain().is_empty(), "the offer is made once");

        guest.say(MESSAGE_REQUEST, &TYPE_UTF8_TEXT.to_le_bytes());
        let sent = guest.drain();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, MESSAGE_CLIPBOARD);
        assert_eq!(&sent[0].1[4..], b"from the mac");

        guest.board.copy("second");
        guest.agent.step();
        assert_eq!(guest.drain()[0].0, MESSAGE_GRAB);
    }

    #[test]
    fn a_guest_copy_is_fetched_and_lands_on_the_pasteboard() {
        let mut guest = Guest::new();
        guest.connect(BY_DEMAND);
        guest.drain();
        guest.say(MESSAGE_GRAB, &TYPE_UTF8_TEXT.to_le_bytes());
        let sent = guest.drain();
        assert_eq!(
            sent,
            [(MESSAGE_REQUEST, TYPE_UTF8_TEXT.to_le_bytes().to_vec())]
        );

        let mut body = TYPE_UTF8_TEXT.to_le_bytes().to_vec();
        body.extend(b"line one\r\nline two\0");
        guest.say(MESSAGE_CLIPBOARD, &body);
        assert_eq!(guest.board.text().as_deref(), Some("line one\nline two"));
        // Putting it there is not a Mac copy to send back.
        guest.agent.step();
        assert!(guest.drain().is_empty());
    }

    #[test]
    fn unsolicited_or_other_typed_clipboard_data_is_ignored() {
        let mut guest = Guest::new();
        guest.connect(BY_DEMAND);
        guest.drain();
        let mut body = TYPE_UTF8_TEXT.to_le_bytes().to_vec();
        body.extend(b"nobody asked");
        guest.say(MESSAGE_CLIPBOARD, &body);
        assert_eq!(guest.board.text(), None);
        // A grab that offers only an image is not something to request.
        guest.say(MESSAGE_GRAB, &2u32.to_le_bytes());
        assert!(guest.drain().is_empty());
    }

    #[test]
    fn crlf_guests_get_crlf() {
        let mut guest = Guest::new();
        guest.connect(BY_DEMAND | (1 << CAP_GUEST_LINEEND_CRLF));
        guest.drain();
        guest.board.copy("a\nb");
        guest.say(MESSAGE_REQUEST, &TYPE_UTF8_TEXT.to_le_bytes());
        let sent = guest.drain();
        let clipboard = sent.iter().find(|m| m.0 == MESSAGE_CLIPBOARD).unwrap();
        assert_eq!(&clipboard.1[4..], b"a\r\nb");
    }

    #[test]
    fn nothing_is_shared_with_an_agent_that_lacks_clipboard_by_demand() {
        let mut guest = Guest::new();
        guest.board.copy("private");
        guest.connect(0);
        guest.drain();
        guest.agent.step();
        guest.say(MESSAGE_REQUEST, &TYPE_UTF8_TEXT.to_le_bytes());
        guest.say(MESSAGE_GRAB, &TYPE_UTF8_TEXT.to_le_bytes());
        assert!(guest.drain().is_empty());
    }

    #[test]
    fn large_text_crosses_in_chunks_and_reassembles() {
        let mut guest = Guest::new();
        guest.connect(BY_DEMAND);
        guest.drain();
        guest.say(MESSAGE_GRAB, &TYPE_UTF8_TEXT.to_le_bytes());
        guest.drain();
        let text = "0123456789abcdef".repeat(4000);
        let mut body = TYPE_UTF8_TEXT.to_le_bytes().to_vec();
        body.extend(text.as_bytes());
        let framed = frame(MESSAGE_CLIPBOARD, &body);
        // Delivered in odd-sized pieces, as a serial port may.
        for piece in framed.chunks(777) {
            guest.link.test_from_guest(piece);
            guest.agent.step();
        }
        assert_eq!(guest.board.text(), Some(text.clone()));

        // And back, in chunks no larger than the limit.
        guest.board.copy(&text);
        guest.agent.step();
        guest.drain();
        guest.say(MESSAGE_REQUEST, &TYPE_UTF8_TEXT.to_le_bytes());
        let sent = guest.drain();
        assert_eq!(sent[0].0, MESSAGE_CLIPBOARD);
        assert_eq!(&sent[0].1[4..], text.as_bytes());
    }

    #[test]
    fn an_oversized_message_is_skipped_and_the_stream_recovers() {
        let mut guest = Guest::new();
        guest.connect(BY_DEMAND);
        guest.drain();
        // A header claiming 100 MiB, with its first chunk and nothing more
        // than filler after it, then a good message.
        let mut huge = Vec::new();
        huge.extend(PROTOCOL.to_le_bytes());
        huge.extend(MESSAGE_CLIPBOARD.to_le_bytes());
        huge.extend(0u64.to_le_bytes());
        huge.extend((100u32 << 20).to_le_bytes());
        huge.extend(vec![b'x'; 500]);
        let mut chunk = Vec::new();
        chunk.extend(2u32.to_le_bytes());
        chunk.extend((huge.len() as u32).to_le_bytes());
        chunk.extend(&huge);
        guest.link.test_from_guest(&chunk);
        guest.agent.step();
        assert!(guest.agent.message.is_empty(), "nothing is buffered for it");
        assert!(guest.agent.skip > 99 << 20);
        // A broken chunk header resets the framing instead.
        guest
            .link
            .test_from_guest(&[0, 0, 0, 0, 0xff, 0xff, 0xff, 0x7f]);
        guest.agent.step();
        assert_eq!(guest.agent.skip, 0);
        guest.say(MESSAGE_GRAB, &TYPE_UTF8_TEXT.to_le_bytes());
        assert_eq!(guest.drain()[0].0, MESSAGE_REQUEST);
    }

    #[test]
    fn reconnecting_starts_over() {
        let mut guest = Guest::new();
        guest.board.copy("again");
        guest.connect(BY_DEMAND);
        guest.drain();
        guest.link.test_open(false);
        guest.agent.step();
        guest.link.test_open(true);
        guest.agent.step();
        let sent = guest.drain();
        assert_eq!(sent[0].0, MESSAGE_ANNOUNCE_CAPABILITIES);
        guest.say(
            MESSAGE_ANNOUNCE_CAPABILITIES,
            &[&0u32.to_le_bytes()[..], &BY_DEMAND.to_le_bytes()].concat(),
        );
        assert_eq!(guest.drain()[0].0, MESSAGE_GRAB, "offered afresh");
    }
    const SELECTION: u32 = 1 << CAP_CLIPBOARD_SELECTION;
    const SERIAL: u32 = 1 << CAP_CLIPBOARD_GRAB_SERIAL;

    #[test]
    fn with_selection_and_serial_negotiated_messages_carry_both() {
        let mut guest = Guest::new();
        guest.board.copy("offered");
        guest.connect(BY_DEMAND | SELECTION | SERIAL);
        // The host's offer: selection byte (the clipboard), then a serial,
        // then the type.
        let sent = guest.drain();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, MESSAGE_GRAB);
        assert_eq!(&sent[0].1[0..4], [0, 0, 0, 0]);
        assert_eq!(word(&sent[0].1, 4), Some(1), "the first serial");
        assert_eq!(word(&sent[0].1, 8), Some(TYPE_UTF8_TEXT));
        guest.board.copy("again");
        guest.agent.step();
        assert_eq!(word(&guest.drain()[0].1, 4), Some(2));

        // The guest asks for it: selection byte, then the type.
        guest.say(
            MESSAGE_REQUEST,
            &[&[0u8; 4][..], &TYPE_UTF8_TEXT.to_le_bytes()].concat(),
        );
        let sent = guest.drain();
        let clipboard = sent.iter().find(|m| m.0 == MESSAGE_CLIPBOARD).unwrap();
        assert_eq!(&clipboard.1[0..4], [0, 0, 0, 0]);
        assert_eq!(word(&clipboard.1, 4), Some(TYPE_UTF8_TEXT));
        assert_eq!(&clipboard.1[8..], b"again");

        // A guest copy: grab (selection, serial, type), request, data.
        let grab = [
            &[0u8; 4][..],
            &7u32.to_le_bytes(),
            &TYPE_UTF8_TEXT.to_le_bytes(),
        ]
        .concat();
        guest.say(MESSAGE_GRAB, &grab);
        let sent = guest.drain();
        assert_eq!(sent[0].0, MESSAGE_REQUEST);
        assert_eq!(&sent[0].1[0..4], [0, 0, 0, 0]);
        assert_eq!(word(&sent[0].1, 4), Some(TYPE_UTF8_TEXT));
        let data = [
            &[0u8; 4][..],
            &TYPE_UTF8_TEXT.to_le_bytes(),
            b"from the guest",
        ]
        .concat();
        guest.say(MESSAGE_CLIPBOARD, &data);
        assert_eq!(guest.board.text().as_deref(), Some("from the guest"));
    }

    #[test]
    fn stale_serials_and_other_selections_are_ignored() {
        let mut guest = Guest::new();
        guest.connect(BY_DEMAND | SELECTION | SERIAL);
        guest.drain();
        let grab = |selection: u8, serial: u32| {
            [
                &[selection, 0, 0, 0][..],
                &serial.to_le_bytes(),
                &TYPE_UTF8_TEXT.to_le_bytes(),
            ]
            .concat()
        };
        guest.say(MESSAGE_GRAB, &grab(0, 5));
        assert_eq!(guest.drain()[0].0, MESSAGE_REQUEST);
        // An older serial is stale.
        guest.say(MESSAGE_GRAB, &grab(0, 4));
        assert!(guest.drain().is_empty());
        // The same or a newer one is not.
        guest.say(MESSAGE_GRAB, &grab(0, 5));
        assert_eq!(guest.drain()[0].0, MESSAGE_REQUEST);
        // Primary selection (X11) is not the clipboard.
        guest.say(MESSAGE_GRAB, &grab(1, 9));
        assert!(guest.drain().is_empty());
        guest.say(
            MESSAGE_REQUEST,
            &[&[1u8, 0, 0, 0][..], &TYPE_UTF8_TEXT.to_le_bytes()].concat(),
        );
        assert!(guest.drain().is_empty());
    }

    #[test]
    fn selection_without_serial_has_no_serial() {
        let mut guest = Guest::new();
        guest.board.copy("x");
        guest.connect(BY_DEMAND | SELECTION);
        let sent = guest.drain();
        assert_eq!(sent[0].0, MESSAGE_GRAB);
        assert_eq!(sent[0].1.len(), 8, "selection and type only");
    }

    #[test]
    fn a_windows_style_agent_that_announces_selection_but_sends_plain_messages() {
        let mut guest = Guest::new();
        guest.board.copy("from the mac");
        // It announces the selection capability (and the host, which needs it
        // announced for the agent to talk, does too).
        guest.connect(BY_DEMAND | SELECTION);
        let offer = guest.drain();
        assert_eq!(offer[0].0, MESSAGE_GRAB);
        // It asks for the text in the plain layout: just the type.
        guest.say(MESSAGE_REQUEST, &TYPE_UTF8_TEXT.to_le_bytes());
        let sent = guest.drain();
        let clipboard = sent.iter().find(|m| m.0 == MESSAGE_CLIPBOARD).unwrap();
        assert_eq!(word(&clipboard.1, 0), Some(TYPE_UTF8_TEXT), "plain reply");
        assert_eq!(&clipboard.1[4..], b"from the mac");

        // Its own copy: a plain one-type grab, answered with a plain request.
        guest.say(MESSAGE_GRAB, &TYPE_UTF8_TEXT.to_le_bytes());
        let sent = guest.drain();
        assert_eq!(sent[0].0, MESSAGE_REQUEST);
        assert_eq!(sent[0].1, TYPE_UTF8_TEXT.to_le_bytes());
        let data = [&TYPE_UTF8_TEXT.to_le_bytes()[..], b"from windows"].concat();
        guest.say(MESSAGE_CLIPBOARD, &data);
        assert_eq!(guest.board.text().as_deref(), Some("from windows"));

        // And a later Mac copy is offered plain too.
        guest.board.copy("again");
        guest.agent.step();
        let sent = guest.drain();
        assert_eq!(sent[0].0, MESSAGE_GRAB);
        assert_eq!(word(&sent[0].1, 0), Some(TYPE_UTF8_TEXT));
    }
}
