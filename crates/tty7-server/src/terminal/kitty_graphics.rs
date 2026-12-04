use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
#[cfg(unix)]
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
use tty7_proto::v1::{
    ImageFormat as WireFormat, ImageSelector as ImageDelete, TerminalImage as Image,
};

/// Cap on a single APC payload (one chunk) we'll buffer before abandoning it.
/// `terminal-browser` chunks direct transmissions into 4 KiB base64 pieces, but
/// the spec only *recommends* chunking — a sender is free to put a whole frame
/// in one command, and an uncompressed 4K RGBA frame is ~44 MB of base64. Size
/// this to admit a one-shot frame that still fits [`MAX_TRANSMISSION_BASE64`];
/// [`ApcTokenizer::push_graphics`] logs whatever it has to drop.
const MAX_APC_PAYLOAD: usize = MAX_TRANSMISSION_BASE64;

/// Cap on the reassembled base64 of one chunked transmission.
///
/// This has to stay under [`tty7_proto::pane::MAX_FRAME`] once decoded:
/// base64 shrinks by 3/4, and [`Image::encode_frame`] prepends the header
/// bytes, so the decoded payload must leave room for the header inside the wire
/// frame. Blowing past `MAX_FRAME` would make `write_frame` fail, which the
/// daemon's writer loop treats as fatal — one oversized image would drop the
/// client's whole connection instead of just that frame. 48 MiB of base64 is
/// ~36 MB of pixels, comfortably more than a 4K full-window RGBA frame (~33 MB)
/// and comfortably under the 64 MiB wire ceiling.
const MAX_TRANSMISSION_BASE64: usize = 48 << 20; // 48 MiB

/// A streaming tokenizer that splits raw output into a *passthrough* byte stream
/// and the kitty graphics commands lifted out of it.
///
/// Feed it raw output bytes. It invokes `on_passthrough` with every byte that is
/// **not** part of a `_G` graphics sequence — that is the exact input with each
/// `ESC _ G … ST` removed, and it is what the daemon appends to the replay ring
/// and forwards to the client. It invokes `on_command` with the complete payload
/// of each `_G` command (the bytes after `ESC _`, terminator excluded — e.g.
/// `Ga=T,f=32,…;<base64>`). Non-graphics APC sequences (any payload not starting
/// with `G`) are passed through verbatim, since only kitty graphics is ours to
/// intercept; everything else must reach the client's VT parser unchanged. State
/// persists across `feed` calls, so a sequence split over several reads is still
/// handled.
pub struct ApcTokenizer {
    /// Bytes of a `_G` command accumulated after `ESC _ G` while it can still
    /// terminate. Cleared whenever a command finishes or is abandoned.
    buf: Vec<u8>,
    state: State,
}

#[derive(Default, Clone, Copy)]
enum State {
    /// Not inside an escape sequence; bytes are passthrough.
    #[default]
    Ground,
    /// Held one `ESC` in ground state; a following `_` opens an APC.
    Esc,
    /// Held `ESC _`; the next byte decides graphics (`G`) vs. passthrough APC.
    ApcStart,
    /// Buffering a `_G` graphics command (stripped from passthrough).
    ApcGraphics,
    /// Saw `ESC` inside a graphics command — a following `\` is the terminator.
    ApcGraphicsEsc,
    /// Forwarding a non-graphics APC as passthrough (bytes kept verbatim).
    PassApc,
    /// Saw `ESC` inside a passthrough APC — a following `\` is the terminator.
    PassApcEsc,
    /// Dropping an abandoned/oversized graphics APC (emitted nowhere).
    ApcDrop,
    /// Saw `ESC` inside a dropped APC — a following `\` is the terminator.
    ApcDropEsc,
}

impl Default for ApcTokenizer {
    fn default() -> Self {
        Self::new()
    }
}

impl ApcTokenizer {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            state: State::Ground,
        }
    }

    /// Feed one chunk of output. `on_passthrough` receives runs of non-graphics
    /// bytes (the input minus every `ESC _ G … ST`); `on_command` receives the
    /// `G…` payload of each graphics command that terminates within the chunk.
    ///
    /// Like the OSC tokenizer, the states that dominate a real stream — `Ground`
    /// between sequences, and the scan-to-terminator states inside an APC — skip
    /// ahead with SIMD `memchr` rather than stepping per byte; only the few
    /// escape-decision states step one byte at a time. APC has no `BEL`
    /// terminator (kitty always closes with `ST`), so only `ESC` can end a
    /// payload. A held `ESC`/`ESC _` that later proves to be passthrough is
    /// re-emitted as a constant, so nothing needs to survive across `feed` calls
    /// but the small state tag and the graphics buffer.
    pub fn feed(
        &mut self,
        bytes: &[u8],
        mut on_passthrough: impl FnMut(&[u8]),
        mut on_command: impl FnMut(&[u8]),
    ) {
        let mut i = 0;
        while i < bytes.len() {
            match self.state {
                State::Ground => match memchr::memchr(0x1b, &bytes[i..]) {
                    Some(off) => {
                        if off > 0 {
                            on_passthrough(&bytes[i..i + off]);
                        }
                        self.state = State::Esc;
                        i += off + 1;
                    }
                    None => {
                        on_passthrough(&bytes[i..]);
                        return;
                    }
                },
                State::PassApc => match memchr::memchr(0x1b, &bytes[i..]) {
                    Some(off) => {
                        if off > 0 {
                            on_passthrough(&bytes[i..i + off]);
                        }
                        self.state = State::PassApcEsc;
                        i += off + 1;
                    }
                    None => {
                        on_passthrough(&bytes[i..]);
                        return;
                    }
                },
                State::ApcDrop => match memchr::memchr(0x1b, &bytes[i..]) {
                    Some(off) => {
                        self.state = State::ApcDropEsc;
                        i += off + 1;
                    }
                    None => return,
                },
                State::ApcGraphics => match memchr::memchr(0x1b, &bytes[i..]) {
                    Some(off) => {
                        if self.push_graphics(&bytes[i..i + off]) {
                            self.state = State::ApcGraphicsEsc;
                            i += off + 1;
                        } else {
                            // Oversized: abandon and let the drop state consume
                            // the terminator we just found (leave `i` on the ESC).
                            self.state = State::ApcDrop;
                            i += off;
                        }
                    }
                    None => {
                        if !self.push_graphics(&bytes[i..]) {
                            self.state = State::ApcDrop;
                        }
                        return;
                    }
                },
                State::Esc => match bytes[i] {
                    b'_' => {
                        self.buf.clear();
                        self.state = State::ApcStart;
                        i += 1;
                    }
                    // A run of ESCs: the earlier one was a lone ESC (passthrough);
                    // keep the newest one held.
                    0x1b => {
                        on_passthrough(b"\x1b");
                        i += 1;
                    }
                    // The ESC began some other escape: emit it and re-examine this
                    // byte from ground (it is not an ESC, so it joins the run).
                    _ => {
                        on_passthrough(b"\x1b");
                        self.state = State::Ground;
                    }
                },
                State::ApcStart => {
                    if bytes[i] == b'G' {
                        self.buf.clear();
                        self.buf.push(b'G');
                        self.state = State::ApcGraphics;
                        i += 1;
                    } else {
                        // Not ours: emit the held `ESC _` and forward the rest of
                        // the APC verbatim (re-examine this byte in `PassApc`).
                        on_passthrough(b"\x1b_");
                        self.state = State::PassApc;
                    }
                }
                State::ApcGraphicsEsc => match bytes[i] {
                    b'\\' => {
                        on_command(&self.buf);
                        self.buf.clear();
                        self.state = State::Ground;
                        i += 1;
                    }
                    0x1b => i += 1, // a run of ESCs; stay poised for `\`
                    // A bare `ESC _` re-opens: the next byte decides graphics again.
                    b'_' => {
                        self.buf.clear();
                        self.state = State::ApcStart;
                        i += 1;
                    }
                    // ESC began some other escape: abandon this graphics command.
                    // Its bytes were meant as graphics, so they stay stripped —
                    // but the escape itself belongs to the terminal, so forward
                    // it and re-examine this byte from Ground rather than eating
                    // both. Swallowing them would turn a `\x1b[31m` that follows
                    // an unterminated graphics command into literal `31m`.
                    _ => {
                        self.buf.clear();
                        on_passthrough(b"\x1b");
                        self.state = State::Ground;
                    }
                },
                State::PassApcEsc => match bytes[i] {
                    b'\\' => {
                        on_passthrough(b"\x1b\\"); // ST is part of the forwarded APC
                        self.state = State::Ground;
                        i += 1;
                    }
                    0x1b => {
                        on_passthrough(b"\x1b"); // a lone ESC in APC data
                        i += 1;
                    }
                    // A bare `ESC _` re-opens, same as the two graphics states
                    // do. Without this, a foreign APC that never sends its ST
                    // swallows every `ESC _G …` after it — the graphics get
                    // forwarded as APC text that the client's vte then discards,
                    // so the image is simply lost.
                    b'_' => {
                        self.buf.clear();
                        self.state = State::ApcStart;
                        i += 1;
                    }
                    _ => {
                        on_passthrough(b"\x1b");
                        self.state = State::PassApc; // re-examine this byte
                    }
                },
                State::ApcDropEsc => match bytes[i] {
                    b'\\' => {
                        self.state = State::Ground;
                        i += 1;
                    }
                    0x1b => i += 1,
                    b'_' => {
                        self.buf.clear();
                        self.state = State::ApcStart;
                        i += 1;
                    }
                    // As in `ApcGraphicsEsc`: the dropped command's bytes stay
                    // stripped, but the escape that interrupted it is the
                    // terminal's and has to reach the client intact.
                    _ => {
                        on_passthrough(b"\x1b");
                        self.state = State::Ground;
                    }
                },
            }
        }
    }

    /// Append a run to the graphics buffer; returns `false` (and clears the
    /// buffer) if it would exceed [`MAX_APC_PAYLOAD`], signalling the caller to
    /// abandon the command.
    fn push_graphics(&mut self, run: &[u8]) -> bool {
        if self.buf.len() + run.len() > MAX_APC_PAYLOAD {
            log::debug!(
                "kitty graphics: dropping a command whose payload passed {MAX_APC_PAYLOAD} bytes"
            );
            self.buf.clear();
            return false;
        }
        self.buf.extend_from_slice(run);
        true
    }
}

/// Daemon-side splitter: the [`ApcTokenizer`] wired to a [`GraphicsParser`].
///
/// This is the one type the PTY reader loop touches. Feed it raw output and a
/// passthrough sink; it strips every kitty graphics sequence, funnels the
/// passthrough bytes to the sink (for the replay ring and the client), and
/// returns the decoded graphics [`Event`]s — query replies to write back to the
/// PTY, and images to forward out-of-band.
#[derive(Default)]
pub struct GraphicsSniffer {
    tokenizer: ApcTokenizer,
    parser: GraphicsParser,
}

impl GraphicsSniffer {
    /// A sniffer whose parser may honor file/shm transfer (local pane only).
    /// See [`GraphicsParser::new_local`].
    pub fn new_local(local: bool) -> Self {
        Self {
            tokenizer: ApcTokenizer::new(),
            parser: GraphicsParser::new_local(local),
        }
    }

    /// Update whether the sender currently shares this host's filesystem. A pane
    /// is local when tty7 spawned a local shell and no foreground `ssh` owns the
    /// PTY; that can flip mid-session, and it gates whether the next `a=q` probe
    /// is answered `OK` for file/shm transfer. Cheap enough to call per chunk.
    pub fn set_local(&mut self, local: bool) {
        self.parser.local = local;
    }

    /// Feed one chunk of raw PTY output. `on_passthrough` receives the byte
    /// stream with all graphics sequences removed; the returned events are the
    /// queries/images/deletes that completed within this chunk, in order.
    ///
    /// This drops the *relative order* of passthrough vs. events; for the daemon
    /// loop, prefer [`sniff`](Self::sniff), which preserves it. Retained as the
    /// low-level primitive the unit tests drive.
    #[cfg(test)]
    pub fn feed(&mut self, bytes: &[u8], on_passthrough: impl FnMut(&[u8])) -> Vec<Event> {
        let Self { tokenizer, parser } = self;
        let mut events = Vec::new();
        tokenizer.feed(bytes, on_passthrough, |cmd| {
            if let Some(ev) = parser.feed(cmd) {
                events.push(ev);
            }
        });
        events
    }

    /// Feed a chunk and get back its content **in stream order**, taking a
    /// zero-copy fast path on the overwhelmingly common chunk that carries no
    /// graphics at all.
    ///
    /// Order matters: a kitty image is placed at the cursor cell as it stood
    /// *when its command appeared in the stream*, so the client must apply the
    /// text before an image before resolving that image's anchor. Returning
    /// ordered [`Segment`]s lets the daemon forward `Output`/`Image` frames
    /// interleaved exactly as they arrived, so the client's mirror cursor is
    /// correct at each placement.
    ///
    /// The fast path fires when the tokenizer is between sequences *and* the
    /// chunk holds no APC opener (`ESC _`) — then the input **is** one big
    /// output segment, returned borrowed with no allocation. A build's worth of
    /// colored stdout (full of CSI escapes but no APC) stays on this path. The
    /// trailing-`ESC` guard keeps an `ESC _` straddling a chunk boundary on the
    /// slow path, where the held-`ESC` state carries it across correctly.
    pub fn sniff<'a>(&mut self, bytes: &'a [u8]) -> Sniffed<'a> {
        if matches!(self.tokenizer.state, State::Ground)
            && bytes.last() != Some(&0x1b)
            && memchr::memmem::find(bytes, b"\x1b_").is_none()
        {
            return Sniffed::Plain(bytes);
        }
        let Self { tokenizer, parser } = self;
        // Both tokenizer callbacks push onto the same segment list; `RefCell`
        // lets the passthrough and command sinks share it without either taking
        // a lasting mutable borrow the borrow checker would reject.
        let segments: std::cell::RefCell<Vec<Segment>> = std::cell::RefCell::new(Vec::new());
        tokenizer.feed(
            bytes,
            |run| {
                // Coalesce adjacent passthrough runs into one output segment so
                // the client applies them in a single `advance`.
                let mut segs = segments.borrow_mut();
                if let Some(Segment::Output(buf)) = segs.last_mut() {
                    buf.extend_from_slice(run);
                } else {
                    segs.push(Segment::Output(run.to_vec()));
                }
            },
            |cmd| {
                if let Some(ev) = parser.feed(cmd) {
                    segments.borrow_mut().push(Segment::from(ev));
                }
            },
        );
        Sniffed::Segments(segments.into_inner())
    }
}

/// One ordered piece of a sniffed chunk — see [`GraphicsSniffer::sniff`].
#[derive(Debug, Clone, PartialEq)]
pub enum Segment {
    /// Non-graphics bytes to append to the ring / forward as `Output`.
    Output(Vec<u8>),
    /// An `a=q` reply to write back to the PTY.
    Query(Vec<u8>),
    /// An image to forward out-of-band.
    Image(Image),
    /// A file/shm transmission the daemon must resolve into pixels before
    /// forwarding (local panes only). See [`MediumTransfer`].
    ImageFromMedium(MediumTransfer),
    /// A delete to forward out-of-band.
    Delete(ImageDelete),
}

impl From<Event> for Segment {
    fn from(ev: Event) -> Self {
        match ev {
            Event::Query { reply, .. } => Segment::Query(reply),
            Event::Image(img) => Segment::Image(img),
            Event::ImageFromMedium(t) => Segment::ImageFromMedium(t),
            Event::Delete(c) => Segment::Delete(ImageDelete {
                // A bare `a=d` with no `d=` means "delete all visible placements",
                // which kitty spells `a` — normalize the unset case to it.
                target: Some(u32::from(if c.delete == 0 { b'a' } else { c.delete })),
                id: c.id,
                placement: c.placement,
            }),
        }
    }
}

/// The result of [`GraphicsSniffer::sniff`]: either the whole chunk borrowed as
/// output (the graphics-free fast path), or ordered [`Segment`]s.
pub enum Sniffed<'a> {
    /// No graphics in this chunk: the input is output, verbatim and borrowed.
    Plain(&'a [u8]),
    /// Graphics present: apply these in order.
    Segments(Vec<Segment>),
}

/// The kitty action key (`a=`). Only the variants tty7 acts on are named; the
/// rest of the protocol (frames, animation, compose) folds into `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `a=q` — query whether a transmission would succeed. We must reply.
    Query,
    /// `a=t` — transmit only (no display). Rare from our target sender.
    Transmit,
    /// `a=T` — transmit and display.
    TransmitAndDisplay,
    /// `a=p` — display a previously transmitted image.
    Display,
    /// `a=d` — delete image(s)/placement(s).
    Delete,
    /// Any action we don't specifically handle.
    Other,
}

/// The transmission medium key (`t=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Medium {
    /// `t=d` — direct: the payload is (base64) the image data itself.
    Direct,
    /// `t=f` — a filesystem path to the data.
    File,
    /// `t=s` — a POSIX shared-memory object name.
    Shared,
    /// `t=t` — a temporary file (deleted after reading).
    TempFile,
}

/// Parsed kitty graphics control keys (the `k=v,k=v` list before the `;`).
///
/// Only the keys tty7 needs are surfaced; unknown keys are ignored so forward
/// protocol additions degrade quietly rather than failing the whole command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Control {
    pub action: Action,
    pub format: WireFormat,
    pub medium: Medium,
    /// `o=z` — payload is zlib-compressed.
    pub compressed: bool,
    /// `i=` — client-assigned image id (0 = unset).
    pub id: u32,
    /// `I=` — client-assigned image number (0 = unset).
    pub number: u32,
    /// `p=` — placement id (0 = unset).
    pub placement: u32,
    /// `s=` — source pixel width.
    pub width: u32,
    /// `v=` — source pixel height.
    pub height: u32,
    /// `c=` — columns to display across (0 = derive from pixels).
    pub cols: u32,
    /// `r=` — rows to display down (0 = derive from pixels).
    pub rows: u32,
    /// `m=1` — more chunks follow.
    pub more: bool,
    /// `d=` — delete target (only meaningful for `a=d`).
    pub delete: u8,
    /// `q=` — suppress responses (1 = errors only, 2 = all).
    pub quiet: u8,
    /// `O=` — byte offset into a file/shm object (file/shm mediums only).
    pub offset: u32,
    /// `S=` — number of bytes to read from a file/shm object (0 = to end).
    pub size: u32,
}

impl Default for Control {
    fn default() -> Self {
        // Protocol defaults: a=t, f=32, t=d, no compression.
        Self {
            action: Action::Transmit,
            format: WireFormat::Rgba,
            medium: Medium::Direct,
            compressed: false,
            id: 0,
            number: 0,
            placement: 0,
            width: 0,
            height: 0,
            cols: 0,
            rows: 0,
            more: false,
            delete: 0,
            quiet: 0,
            offset: 0,
            size: 0,
        }
    }
}

impl Control {
    /// Parse the control section of a `_G` command — the `G…` payload up to (but
    /// not including) the first `;`. The leading `G` is part of the first key
    /// name's position, i.e. the payload is `Ga=T,f=32,…;<data>`; we accept the
    /// whole `G…;…` slice and split on the `;`.
    pub fn parse(payload: &[u8]) -> Option<Self> {
        // Strip the leading `G` identifier.
        let rest = payload.strip_prefix(b"G")?;
        let control = match rest.iter().position(|&b| b == b';') {
            Some(pos) => &rest[..pos],
            None => rest, // no payload section (e.g. `a=d`)
        };
        let mut c = Control::default();
        for pair in control.split(|&b| b == b',') {
            if pair.is_empty() {
                continue;
            }
            let mut kv = pair.splitn(2, |&b| b == b'=');
            let key = kv.next().unwrap_or(b"");
            let val = kv.next().unwrap_or(b"");
            let num = || parse_u32(val);
            match key {
                b"a" => {
                    c.action = match val {
                        b"q" => Action::Query,
                        b"t" => Action::Transmit,
                        b"T" => Action::TransmitAndDisplay,
                        b"p" => Action::Display,
                        b"d" => Action::Delete,
                        _ => Action::Other,
                    }
                }
                b"f" => {
                    c.format = match val {
                        b"24" => WireFormat::Rgb,
                        b"100" => WireFormat::Png,
                        _ => WireFormat::Rgba, // 32 and the default
                    }
                }
                b"t" => {
                    c.medium = match val {
                        b"f" => Medium::File,
                        b"s" => Medium::Shared,
                        b"t" => Medium::TempFile,
                        _ => Medium::Direct,
                    }
                }
                b"o" => c.compressed = val == b"z",
                b"i" => c.id = num(),
                b"I" => c.number = num(),
                b"p" => c.placement = num(),
                b"s" => c.width = num(),
                b"v" => c.height = num(),
                b"c" => c.cols = num(),
                b"r" => c.rows = num(),
                b"m" => c.more = val == b"1",
                b"d" => c.delete = val.first().copied().unwrap_or(0),
                // Clamp rather than truncate: `q=256` must not wrap to 0 and
                // turn a request for silence into a request for chatter.
                b"q" => c.quiet = num().min(u8::MAX as u32) as u8,
                b"O" => c.offset = num(),
                b"S" => c.size = num(),
                _ => {} // unknown key: ignore
            }
        }
        Some(c)
    }
}

fn parse_u32(bytes: &[u8]) -> u32 {
    let mut n: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return 0;
        }
        n = n.saturating_mul(10).saturating_add((b - b'0') as u32);
    }
    n
}

/// The `;`-separated data section of a `_G` command (may be empty).
fn payload_data(command: &[u8]) -> &[u8] {
    match command.iter().position(|&b| b == b';') {
        Some(pos) => &command[pos + 1..],
        None => &[],
    }
}

impl MediumTransfer {
    /// Resolve the referenced bytes into an [`Image`] by reading the file or
    /// `mmap`ing the POSIX shm object this transfer names, then unlinking it (a
    /// [`Medium::TempFile`] and any shm object are one-shot handoffs the sender
    /// expects the terminal to consume and remove; a plain [`Medium::File`] is
    /// left in place). Runs on the daemon reader thread of a *local* pane, where
    /// the name resolves on this host. Returns `None` if the name is unusable or
    /// the object can't be read.
    ///
    /// The pixels come back *uncompressed* unless the sender set `o=z`: a sender
    /// that reaches for shared memory does so precisely to avoid the zlib the
    /// inline path forces, so this is the fast path that skips the client-side
    /// inflate entirely.
    #[cfg(unix)]
    pub fn resolve(&self) -> Option<Image> {
        let data = match self.medium {
            Medium::Shared => self.read_shared()?,
            Medium::File | Medium::TempFile => self.read_file()?,
            // Direct never becomes a MediumTransfer.
            Medium::Direct => return None,
        };
        Some(Image {
            id: self.id,
            number: self.number,
            placement: self.placement,
            width: Some(self.width),
            height: Some(self.height),
            cols: self.cols,
            rows: self.rows,
            data,
            format: Some(self.format as i32),
            compressed: self.compressed,
        })
    }

    #[cfg(not(unix))]
    pub fn resolve(&self) -> Option<Image> {
        None
    }

    /// The `offset..offset+size` slice of `buf` (or `offset..` when `size == 0`),
    /// copied out. `None` if `offset` itself falls outside the object; an `S=`
    /// that runs past the end is *truncated* to what's there rather than
    /// discarding the frame, which is what kitty does.
    #[cfg(unix)]
    fn slice_region(&self, buf: &[u8]) -> Option<Vec<u8>> {
        let start = self.offset as usize;
        if start > buf.len() {
            return None;
        }
        let end = if self.size == 0 {
            buf.len()
        } else {
            start.saturating_add(self.size as usize).min(buf.len())
        };
        buf.get(start..end).map(<[u8]>::to_vec)
    }

    #[cfg(unix)]
    fn read_file(&self) -> Option<Vec<u8>> {
        use std::io::Read as _;
        use std::os::unix::ffi::OsStringExt;
        let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(self.name.clone()));

        // Read through a bounded reader, not `fs::read`. The name is attacker
        // -reachable (any program that can write to the pty picks it), and
        // `fs::read` on `/dev/zero` never returns — on the daemon *reader*
        // thread, which would wedge the pane's whole output path. Refusing
        // anything that isn't a regular file also keeps us off fifos and
        // devices, where the open itself can block.
        let file = std::fs::File::open(&path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() as usize > MAX_IMAGE_BYTES {
            return None;
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > MAX_IMAGE_BYTES {
            return None;
        }

        let out = self.slice_region(&bytes)?;
        // A temp file is the sender's one-shot handoff: remove it after reading
        // so the browser's per-frame temp files don't pile up. A named `t=f`
        // file is the sender's to manage; leave it.
        //
        // Only unlink inside a known temp directory. `name` is an arbitrary path
        // out of an escape sequence — `cat`ing a hostile file is enough to send
        // one — so an unqualified `remove_file` here would delete anything the
        // user can, `~/.ssh/id_ed25519` included. The spec requires this check
        // for exactly that reason.
        if self.medium == Medium::TempFile && path_is_in_temp_dir(&path) {
            let _ = std::fs::remove_file(&path);
        }
        Some(out)
    }

    /// `shm_open` + `mmap` the object, copy out the requested region, then
    /// `shm_unlink` it (the sender allocates a fresh object per frame and
    /// expects the terminal to reclaim it — matching kitty/ghostty).
    #[cfg(unix)]
    fn read_shared(&self) -> Option<Vec<u8>> {
        use std::os::raw::c_void;
        // A POSIX shm name is a single `/`-prefixed component — no embedded
        // separators, no `..`. Some platforms resolve `shm_open` against the
        // filesystem, where a name like `/../../etc/passwd` would escape the shm
        // namespace and reach a real path we'd then `shm_unlink`.
        if !shm_name_is_wellformed(&self.name) {
            return None;
        }
        // The name must be a C string; kitty shm names look like `/px-…`.
        let cname = std::ffi::CString::new(self.name.clone()).ok()?;
        // SAFETY: FFI. `shm_open` with O_RDONLY on a name the sender created;
        // we only ever read, mmap read-only, and always munmap/close/unlink on
        // every exit path below.
        unsafe {
            let fd = libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0);
            if fd < 0 {
                return None;
            }
            // Size the mapping from the object itself; the sender may not send
            // `S=`, and mapping past the end would fault on access.
            // Refuse an object bigger than a frame can carry rather than mapping
            // and copying it out only for the send to fail downstream.
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) != 0
                || st.st_size <= 0
                || st.st_size as u64 > MAX_IMAGE_BYTES as u64
            {
                libc::close(fd);
                libc::shm_unlink(cname.as_ptr());
                return None;
            }
            let len = st.st_size as usize;
            let addr = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            );
            libc::close(fd);
            if addr == libc::MAP_FAILED {
                libc::shm_unlink(cname.as_ptr());
                return None;
            }
            let mapped = std::slice::from_raw_parts(addr as *const u8, len);
            let out = self.slice_region(mapped);
            libc::munmap(addr as *mut c_void, len);
            // One-shot: the sender expects us to reclaim the object.
            libc::shm_unlink(cname.as_ptr());
            out
        }
    }
}

/// Whether `path` sits inside a directory the platform hands out for temp files,
/// which is the only place a `t=t` handoff may be unlinked.
///
/// Compares *canonicalized* paths so `/tmp/../home/me/.ssh/id_ed25519` — which
/// has the right prefix textually — doesn't pass. On macOS `TMPDIR` is a
/// per-user path under `/var/folders/…` that canonicalizes through the
/// `/private` symlink, so `std::env::temp_dir()` is canonicalized too rather
/// than compared raw.
#[cfg(unix)]
fn path_is_in_temp_dir(path: &std::path::Path) -> bool {
    let Ok(real) = path.canonicalize() else {
        return false;
    };
    // `/dev/shm` is where a `t=t` sender that wanted shm-like semantics without
    // `shm_open` puts its handoff; kitty accepts it alongside the temp dirs.
    let candidates = [
        std::env::temp_dir(),
        std::path::PathBuf::from("/tmp"),
        std::path::PathBuf::from("/dev/shm"),
    ];
    candidates.iter().any(|dir| {
        dir.canonicalize()
            .is_ok_and(|d| real.starts_with(&d) && real != d)
    })
}

/// Whether `name` is a well-formed POSIX shm object name: a leading `/` followed
/// by one non-empty component with no further separators and no `.`/`..`.
#[cfg(unix)]
fn shm_name_is_wellformed(name: &[u8]) -> bool {
    // POSIX caps the name at NAME_MAX; 255 is the floor every platform we build
    // for meets, and no real sender comes close.
    if name.len() < 2 || name.len() > 255 || name[0] != b'/' {
        return false;
    }
    let rest = &name[1..];
    !rest.contains(&b'/') && !rest.contains(&0) && rest != b"." && rest != b".."
}

/// What a fed command turned into. Query/Delete carry no pixels; the caller
/// writes the query reply back to the PTY and applies deletes to its store.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// An `a=q` probe. `reply` is the bytes to write to the PTY; `honored` says
    /// whether we accepted the requested medium (for logging/metrics only).
    Query { reply: Vec<u8>, honored: bool },
    /// A complete image transmission (`a=T`/`a=t`).
    Image(Image),
    /// A transmission whose pixels live in a file or POSIX shm object rather
    /// than inline in the escape. The parser can't read the filesystem (it must
    /// stay pure and host-agnostic), so it hands the reference to the daemon
    /// pane — which is co-located with the sender on a *local* pane — to `mmap`
    /// / read and unlink. This is the zero-copy, zero-inflate path a sender like
    /// `terminal-browser` prefers; see [`MediumTransfer`].
    ImageFromMedium(MediumTransfer),
    /// An `a=d` delete request.
    Delete(Control),
}

/// A file/shm transmission the daemon must resolve into pixels. The `name` is
/// the (base64-decoded) payload the sender put after the `;`: a filesystem path
/// for [`Medium::File`]/[`Medium::TempFile`], or a POSIX shm object name for
/// [`Medium::Shared`]. `offset`/`size` bound the region to read (`size == 0`
/// means "to end of object"). All the metadata needed to build the final
/// [`Image`] rides along so the daemon does no parsing of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediumTransfer {
    pub medium: Medium,
    pub name: Vec<u8>,
    pub offset: u32,
    pub size: u32,
    pub id: u32,
    pub number: u32,
    pub placement: u32,
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
    pub format: WireFormat,
    /// Whether the referenced bytes are zlib-compressed (`o=z`). A sender that
    /// picks shm/file for speed sends raw pixels, but honor the flag regardless.
    pub compressed: bool,
}

/// State for reassembling a chunked (`m=1`) direct transmission. Kitty
/// serializes chunked transmissions — only one is in flight at a time — so a
/// single pending accumulator suffices.
#[derive(Default)]
struct Pending {
    control: Control,
    /// Accumulated *base64* text across chunks (decoded once, at the end).
    base64: Vec<u8>,
}

/// Reassembles and decodes kitty graphics commands emitted by [`ApcTokenizer`].
///
/// Feed it each `_G` command payload; it returns zero or more [`Event`]s. It
/// owns the chunk-reassembly buffer and the base64/zlib decode, so the daemon
/// pane just forwards the resulting [`Image`] out-of-band and writes any
/// [`Event::Query`] reply to the PTY.
#[derive(Default)]
pub struct GraphicsParser {
    pending: Option<Pending>,
    /// Whether the sender shares this host's filesystem (a local pane). Only
    /// then can we honor file/shm transfer, whose names are host-local; a pane
    /// running over SSH must stay on inline `t=d` so the pixels ride the tunnel.
    local: bool,
}

impl GraphicsParser {
    /// A parser that may honor file/shm transfer because the sender is on this
    /// host (see [`GraphicsParser::local`]).
    pub fn new_local(local: bool) -> Self {
        Self {
            local,
            ..Self::default()
        }
    }

    /// Whether a `t=f`/`t=t`/`t=s` transfer can actually be resolved here: the
    /// sender has to share this host's filesystem (a local pane), and
    /// [`MediumTransfer::resolve`] has to have a real implementation on this
    /// platform (it is unix-only). Both `query_reply` and `finalize` route
    /// through this so what we advertise and what we accept can't drift apart.
    fn honors_indirect_media(&self) -> bool {
        self.local && cfg!(unix)
    }

    /// Feed one complete `_G` command payload (the bytes [`ApcTokenizer`]
    /// delivers). Returns an [`Event`] when a command completes (a query, a
    /// finished image, or a delete); returns `None` for an intermediate chunk of
    /// a still-incomplete transmission.
    pub fn feed(&mut self, command: &[u8]) -> Option<Event> {
        let control = Control::parse(command)?;
        let data = payload_data(command);

        // A continuation chunk of a chunked transmission carries only `m=…` — no
        // `a=` — so its action defaults to `Transmit`. Route anything while a
        // transmission is pending straight to the chunk accumulator, which keeps
        // the *first* chunk's real control keys.
        if self.pending.is_some() {
            return self.accept_chunk(control, data);
        }

        match control.action {
            Action::Query => self.query_reply(&control),
            Action::Delete => Some(Event::Delete(control)),
            Action::TransmitAndDisplay | Action::Transmit => self.accept_chunk(control, data),
            // `a=p` places an image transmitted by an *earlier* command, which
            // needs the stored-image table this parser deliberately doesn't
            // keep. Routing it through `accept_chunk` would emit an `Image` with
            // an empty payload — a frame the client can only throw away — so
            // drop it here instead. Senders that split transmit from placement
            // get nothing; `a=T` (the shape every sender tty7 targets uses)
            // is unaffected.
            Action::Display => None,
            // An action we don't handle, with nothing in flight: drop it.
            Action::Other => None,
        }
    }

    /// Append a (possibly first) chunk; finalize when `m` is not set.
    fn accept_chunk(&mut self, control: Control, data: &[u8]) -> Option<Event> {
        // The first chunk carries the real control keys; later chunks repeat
        // only `m=`. Preserve the first chunk's control across the transmission.
        let is_first = self.pending.is_none();
        if is_first {
            self.pending = Some(Pending {
                control,
                base64: Vec::new(),
            });
        }
        let pending = self.pending.as_mut()?;
        pending.base64.extend_from_slice(data);
        if pending.base64.len() > MAX_TRANSMISSION_BASE64 {
            log::debug!(
                "kitty graphics: abandoning a transmission past {MAX_TRANSMISSION_BASE64} base64 bytes"
            );
            self.pending = None; // abandon an oversized transmission
            return None;
        }
        if control.more {
            return None; // more chunks to come
        }
        // Complete: decode and emit.
        let Pending { control, base64 } = self.pending.take()?;
        self.finalize(control, &base64)
    }

    fn finalize(&self, control: Control, base64: &[u8]) -> Option<Event> {
        // Base64-decode the payload once. For direct transmission this *is* the
        // (still-compressed) pixels; for file/shm it's the path/object name.
        let data = BASE64.decode(base64).ok()?;

        // File/shm transfer: the payload names bytes on this host. Hand the
        // reference to the daemon to resolve — but only on a local pane, where
        // the name is meaningful and reading it can't leak across an SSH tunnel.
        // A `query_reply` earlier already refused these mediums on a remote
        // pane, so a well-behaved sender never reaches here; the guard is
        // belt-and-suspenders.
        if control.medium != Medium::Direct {
            if !self.honors_indirect_media() {
                return None;
            }
            return Some(Event::ImageFromMedium(MediumTransfer {
                medium: control.medium,
                name: data,
                offset: control.offset,
                size: control.size,
                id: control.id,
                number: control.number,
                placement: control.placement,
                width: control.width,
                height: control.height,
                cols: control.cols,
                rows: control.rows,
                format: control.format,
                compressed: control.compressed,
            }));
        }

        // Direct: inflation is deferred to the client (`take_rgba8`) so the
        // payload rides the socket — and any SSH tunnel — compressed.
        Some(Event::Image(Image {
            id: control.id,
            number: control.number,
            placement: control.placement,
            width: Some(control.width),
            height: Some(control.height),
            cols: control.cols,
            rows: control.rows,
            data,
            format: Some(control.format as i32),
            compressed: control.compressed,
        }))
    }

    /// Build the `a=q` reply. On a local unix pane we honor direct, file, and
    /// shm transfer, so any of those probes gets `OK`; otherwise only direct is
    /// honored and a `t=f`/`t=s`/`t=t` probe gets an error — which makes a
    /// sender like `terminal-browser` fall back to inline `t=d` on its own.
    ///
    /// The answer has to track what [`MediumTransfer::resolve`] can actually do,
    /// including on the platform axis: it is unix-only, so replying `OK` to a
    /// file/shm probe on Windows would talk a sender into a medium whose every
    /// frame we then silently discard, leaving the pane blank.
    fn query_reply(&self, control: &Control) -> Option<Event> {
        let honored = control.medium == Medium::Direct || self.honors_indirect_media();
        // `q=` asks us to stay quiet: 1 suppresses success replies, 2 suppresses
        // failures too. This matters because the reply is written back to the
        // *PTY* — it arrives as if the user had typed it. A sender that asked
        // for silence and gets `\x1b_Gi=1;OK\x1b\` anyway has those bytes land
        // in its stdin, or, if it already exited, on the shell's input line.
        if control.quiet >= 2 || (control.quiet == 1 && honored) {
            return None;
        }
        let status: &[u8] = if honored { b"OK" } else { b"ENOTSUPPORTED" };
        // Echo back the id (preferred) or number the sender used, exactly as
        // kitty does, so the sender can correlate the reply.
        let mut reply = Vec::with_capacity(32);
        reply.extend_from_slice(b"\x1b_G");
        if control.id != 0 {
            reply.extend_from_slice(format!("i={}", control.id).as_bytes());
        } else if control.number != 0 {
            reply.extend_from_slice(format!("I={}", control.number).as_bytes());
        } else {
            reply.extend_from_slice(b"i=0");
        }
        reply.push(b';');
        reply.extend_from_slice(status);
        reply.extend_from_slice(b"\x1b\\");
        Some(Event::Query { reply, honored })
    }
}
