// Native Kitty graphics protocol implementation.
//
// All encoding lives here as pure functions. I/O lives in `LocalTty` (used in
// local mode). Remote mode skips I/O: encoded bytes flow back to the Lua
// frontend via RPC and the frontend writes them to its own local /dev/tty.
//
// Two transmit modes:
//   `transmit_virtual` (a=T, U=1, c, r): Unicode-placeholder mode. The
//      frontend renders placeholder chars (U+10EEEE) in the buffer with
//      foreground color encoding the image ID; the terminal draws the image
//      where the placeholders are. Image follows buffer text on scroll.
//   `transmit_only` (a=t): no immediate placement. Used for direct-placement
//      mode (paired with `place` later at specific screen coords) and for
//      GIF animation (retransmit each frame to the same image_id; terminal
//      replaces the image data and the placeholders refresh).
//
// Reference: https://sw.kovidgoyal.net/kitty/graphics-protocol/

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use parking_lot::Mutex;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

// --- Mode dispatch ---

pub enum KittyMode {
    /// Backend writes directly to a local TTY (tmux-wrapping if needed).
    Local(LocalTty),
    /// Backend encodes but does not write; the frontend writes to its own TTY.
    Remote,
}

// --- Pure encoding (no I/O) ---

const CHUNK: usize = 4096;

fn write_chunks<F: FnMut(&mut String, &str, bool, bool)>(out: &mut String, b64: &str, mut emit: F) {
    let total = b64.len();
    let mut pos = 0;
    let mut first = true;
    while pos < total {
        let end = (pos + CHUNK).min(total);
        let part = &b64[pos..end];
        let more = end < total;
        emit(out, part, first, more);
        first = false;
        pos = end;
    }
}

/// Transmit-only (`a=t`): used for direct-placement renderer mode and for
/// GIF frame retransmission. No placement happens; caller follows up with
/// `encode_place` (or another transmit, for animation).
pub fn encode_transmit_only(id: u32, png: &[u8]) -> Vec<u8> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
    let mut out = String::with_capacity(b64.len() + 256);
    write_chunks(&mut out, &b64, |out, part, first, more| {
        let m = if more { 1 } else { 0 };
        if first {
            let _ = write!(out, "\x1b_Ga=t,f=100,i={},q=2,m={};{}\x1b\\", id, m, part);
        } else {
            let _ = write!(out, "\x1b_Gm={},q=2;{}\x1b\\", m, part);
        }
    });
    out.into_bytes()
}

/// Transmit data + (re)create the EXPLICIT virtual placement: `a=t` chunks
/// followed by `a=p,U=1,p=1,c,r`, one buffer = one atomic tty write.
///
/// NOT `a=T,U=1`: a display without a placement id gets an INTERNAL id and
/// those accumulate one per transmit (Ghostty graphics_storage.zig: "This
/// allows multiple placements"), which double-draws gif frames as ghosts.
/// An external `p=1` is one-per-(image,placement) and replaced in place,
/// so per-frame retransmits keep exactly one placement with authoritative
/// geometry (no shadows, no crop from grid re-derivation).
pub fn encode_transmit_virtual(id: u32, png: &[u8], cols: u32, rows: u32) -> Vec<u8> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
    let mut out = String::with_capacity(b64.len() + 256);
    write_chunks(&mut out, &b64, |out, part, first, more| {
        let m = if more { 1 } else { 0 };
        if first {
            let _ = write!(out, "\x1b_Ga=t,f=100,i={},q=2,m={};{}\x1b\\", id, m, part);
        } else {
            let _ = write!(out, "\x1b_Gm={},q=2;{}\x1b\\", m, part);
        }
    });
    let _ = write!(
        out,
        "\x1b_Ga=p,U=1,i={},p=1,c={},r={},q=2\x1b\\",
        id, cols, rows
    );
    out.into_bytes()
}

/// (Re)assert the explicit virtual placement WITHOUT retransmitting data:
/// first delete every placement of the image (lowercase `d=i` with no `p=`
/// removes placements only, data stays), then create the single external
/// one. Heals images whose placement was lost or left over as anonymous
/// internals, after which the terminal would fall back to native-size
/// placeholder mapping (renders as a random crop).
pub fn encode_place_virtual(id: u32, cols: u32, rows: u32) -> Vec<u8> {
    format!(
        "\x1b_Ga=d,d=i,i={},q=2\x1b\\\x1b_Ga=p,U=1,i={},p=1,c={},r={},q=2\x1b\\",
        id, id, cols, rows
    )
    .into_bytes()
}

/// Place an already-transmitted image (`a=p`) at the cursor's current position.
/// Caller is responsible for positioning the cursor; see `encode_place_at_screen`.
pub fn encode_place(image_id: u32, placement_id: u32, cols: u32, rows: u32) -> Vec<u8> {
    format!(
        "\x1b_Ga=p,i={},p={},c={},r={},q=2\x1b\\",
        image_id, placement_id, cols, rows
    )
    .into_bytes()
}

/// Place at (`screen_row`, `screen_col`) atomically: save cursor, move, place,
/// restore cursor. One terminal write; no interleaving with other output.
pub fn encode_place_at_screen(
    image_id: u32,
    placement_id: u32,
    cols: u32,
    rows: u32,
    screen_row: u32,
    screen_col: u32,
) -> Vec<u8> {
    format!(
        "\x1b[s\x1b[{};{}H\x1b_Ga=p,i={},p={},c={},r={},q=2\x1b\\\x1b[u",
        screen_row, screen_col, image_id, placement_id, cols, rows
    )
    .into_bytes()
}

/// Delete image (and all its placements) (`a=d, d=I`).
pub fn encode_delete_image(id: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={},q=2\x1b\\", id).into_bytes()
}

/// Delete a specific placement only (`a=d, d=I` with `p=`). Image data stays.
pub fn encode_delete_image_placement(image_id: u32, placement_id: u32) -> Vec<u8> {
    format!(
        "\x1b_Ga=d,d=I,i={},p={},q=2\x1b\\",
        image_id, placement_id
    )
    .into_bytes()
}

/// Delete all images and placements (`a=d, d=A`).
pub fn encode_delete_all() -> Vec<u8> {
    b"\x1b_Ga=d,d=A,q=2\x1b\\".to_vec()
}

/// Delete all VISIBLE placements but keep image data (`a=d, d=a`). Virtual
/// placements auto-recreate from buffer placeholder chars on the terminal's
/// next redraw, so this only clears direct placements (e.g. file-explorer
/// preview leftovers) without disturbing notebook cells or gif animation.
pub fn encode_delete_visible() -> Vec<u8> {
    b"\x1b_Ga=d,d=a,q=2\x1b\\".to_vec()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn wrap_dcs_one(out: &mut Vec<u8>, seg: &[u8]) {
    out.extend_from_slice(b"\x1bPtmux;");
    for &b in seg {
        out.push(b);
        if b == 0x1b {
            out.push(0x1b);
        }
    }
    out.extend_from_slice(b"\x1b\\");
}

/// Wraps terminal bytes in tmux DCS passthrough (`ESC P tmux ; ... ESC \`).
///
/// Payloads with 0 or 1 Kitty graphics APCs (including atomic cursor
/// save/move/place/restore writes like `encode_place_at_screen`) stay in a
/// single DCS envelope. Multi-APC transmissions (such as chunked `a=t`
/// uploads) wrap each APC in its own DCS envelope so no single DCS exceeds
/// tmux's 1 MiB `TMUX_INPUT_BUF_LIMIT`.
pub fn tmux_wrap_chunks(bytes: &[u8]) -> Vec<u8> {
    const APC_START: &[u8] = b"\x1b_G";
    const ST: &[u8] = b"\x1b\\";

    let first = find_subslice(bytes, APC_START);
    let multi = match first {
        Some(p1) => find_subslice(&bytes[p1 + APC_START.len()..], APC_START).is_some(),
        None => false,
    };
    if !multi {
        let mut out = Vec::with_capacity(bytes.len() + 16);
        wrap_dcs_one(&mut out, bytes);
        return out;
    }

    let mut out = Vec::with_capacity(bytes.len() + (bytes.len() / CHUNK + 4) * 16);
    let mut pos = 0;
    while pos < bytes.len() {
        let Some(rel_a) = find_subslice(&bytes[pos..], APC_START) else {
            wrap_dcs_one(&mut out, &bytes[pos..]);
            break;
        };
        let a = pos + rel_a;
        if a > pos {
            wrap_dcs_one(&mut out, &bytes[pos..a]);
            pos = a;
        }
        let body_start = pos + APC_START.len();
        let Some(rel_st) = find_subslice(&bytes[body_start..], ST) else {
            wrap_dcs_one(&mut out, &bytes[pos..]);
            break;
        };
        let end = body_start + rel_st + ST.len();
        wrap_dcs_one(&mut out, &bytes[pos..end]);
        pos = end;
    }
    out
}

// --- Local TTY writer ---

#[derive(Clone)]
pub struct LocalTty {
    inner: Arc<Mutex<LocalTtyInner>>,
}

struct LocalTtyInner {
    path: PathBuf,
    // True when nvim runs inside tmux and escapes need DCS-passthrough wrapping.
    // Cached at open time because TMUX env doesn't change at runtime.
    in_tmux: bool,
}

impl LocalTty {
    pub fn open(path: Option<PathBuf>) -> Result<Self> {
        let in_tmux = std::env::var_os("TMUX").is_some()
            && std::env::var_os("JUPYNVIM_DISABLE_TMUX_PASSTHROUGH").is_none();
        Self::open_with(path, in_tmux)
    }

    /// As `open`, with the tmux decision made by the caller.
    pub fn open_with(path: Option<PathBuf>, in_tmux: bool) -> Result<Self> {
        let p = path.unwrap_or_else(|| PathBuf::from("/dev/tty"));
        OpenOptions::new()
            .write(true)
            .open(&p)
            .with_context(|| format!("cannot open tty {}", p.display()))?;
        Ok(Self {
            inner: Arc::new(Mutex::new(LocalTtyInner { path: p, in_tmux })),
        })
    }

    pub fn write(&self, bytes: &[u8]) -> Result<()> {
        let inner = self.inner.lock();
        let mut f = OpenOptions::new()
            .write(true)
            .open(&inner.path)
            .map_err(|e| anyhow!("tty open: {e}"))?;
        if inner.in_tmux {
            // tmux's `allow-passthrough on` only forwards escapes wrapped as
            // `ESC P tmux ; <body with internal ESCs doubled> ESC \`.
            // Multi-chunk transmissions are wrapped per APC so no single DCS
            // exceeds tmux's 1 MiB input buffer limit.
            let wrapped = tmux_wrap_chunks(bytes);
            f.write_all(&wrapped).map_err(|e| anyhow!("tty write: {e}"))?;
        } else {
            f.write_all(bytes).map_err(|e| anyhow!("tty write: {e}"))?;
        }
        f.flush().ok();
        Ok(())
    }

    /// Writes `bytes` to the tty as they are, never wrapped for tmux: for
    /// escapes that arrive already wrapped (the image library does it).
    pub fn write_raw(&self, bytes: &[u8]) -> Result<()> {
        let inner = self.inner.lock();
        let mut f = OpenOptions::new()
            .write(true)
            .open(&inner.path)
            .map_err(|e| anyhow!("tty open: {e}"))?;
        f.write_all(bytes).map_err(|e| anyhow!("tty write: {e}"))?;
        f.flush().ok();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: Vec<u8>) -> String {
        String::from_utf8(v).unwrap()
    }

    /// A tty that is a file, in tmux or not.
    fn file_tty(tag: &str, in_tmux: bool) -> (LocalTty, PathBuf) {
        let p = std::env::temp_dir().join(format!("jnv-kitty-raw-{}-{}", std::process::id(), tag));
        std::fs::write(&p, b"").unwrap();
        (LocalTty::open_with(Some(p.clone()), in_tmux).unwrap(), p)
    }

    #[test]
    fn write_raw_never_wraps_for_tmux_and_write_does() {
        let esc = b"\x1b_Ga=q,i=1;AAAA\x1b\\".to_vec();
        let (t, p) = file_tty("raw", true);
        t.write_raw(&esc).unwrap();
        let raw = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(raw, esc, "write_raw leaves the bytes as they are in tmux");
        let (t, p) = file_tty("wrapped", true);
        t.write(&esc).unwrap();
        let wrapped = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert!(wrapped.starts_with(b"\x1bPtmux;\x1b\x1b_G"), "write wraps in tmux");
    }

    #[test]
    fn open_nonexistent_tty_fails() {
        let r = LocalTty::open(Some(PathBuf::from("/nonexistent/tty")));
        assert!(r.is_err());
    }

    #[test]
    fn transmit_only_no_u_no_cr() {
        let out = s(encode_transmit_only(42, b"\x89PNG"));
        assert!(out.starts_with("\x1b_Ga=t,f=100,i=42,q=2,m=0;"));
        assert!(!out.contains("U=1"));
        assert!(!out.contains("c="));
        assert!(out.ends_with("\x1b\\"));
    }

    #[test]
    fn transmit_virtual_is_data_plus_explicit_placement() {
        let out = s(encode_transmit_virtual(7, b"\x89PNG", 96, 32));
        // data goes as a plain a=t transmit...
        assert!(out.starts_with("\x1b_Ga=t,f=100,i=7,q=2,m=0;"));
        // ...followed by the explicit virtual placement (fixed p=1)
        assert!(out.ends_with("\x1b_Ga=p,U=1,i=7,p=1,c=96,r=32,q=2\x1b\\"));
        // never the anonymous-placement form (those accumulate per frame)
        assert!(!out.contains("a=T"));
    }

    #[test]
    fn place_virtual_clears_then_creates_one_placement() {
        let out = s(encode_place_virtual(7, 48, 16));
        assert_eq!(
            out,
            "\x1b_Ga=d,d=i,i=7,q=2\x1b\\\x1b_Ga=p,U=1,i=7,p=1,c=48,r=16,q=2\x1b\\"
        );
    }

    #[test]
    fn transmit_chunks_large_payload() {
        // 12 KB of zero bytes -> ~16 KB base64 -> 4 chunks (4096 each).
        let big = vec![0u8; 12_000];
        let out = s(encode_transmit_only(1, &big));
        // First chunk starts with a=t..., continuations start with m=...
        assert!(out.starts_with("\x1b_Ga=t,"));
        let continuations = out.matches("\x1b_Gm=").count();
        assert!(continuations >= 2, "expected multi-chunk, got: {}", continuations);
    }

    #[test]
    fn place_includes_id_and_placement() {
        let out = s(encode_place(3, 99, 56, 14));
        assert_eq!(out, "\x1b_Ga=p,i=3,p=99,c=56,r=14,q=2\x1b\\");
    }

    #[test]
    fn place_at_screen_wraps_with_cursor_save_restore() {
        let out = s(encode_place_at_screen(3, 99, 56, 14, 10, 1));
        assert!(out.starts_with("\x1b[s\x1b[10;1H"));
        assert!(out.contains("a=p,i=3,p=99,c=56,r=14,q=2"));
        assert!(out.ends_with("\x1b[u"));
    }

    #[test]
    fn delete_image_targets_id() {
        assert_eq!(
            s(encode_delete_image(7)),
            "\x1b_Ga=d,d=I,i=7,q=2\x1b\\"
        );
    }

    #[test]
    fn delete_image_placement_targets_both() {
        assert_eq!(
            s(encode_delete_image_placement(7, 99)),
            "\x1b_Ga=d,d=I,i=7,p=99,q=2\x1b\\"
        );
    }

    #[test]
    fn delete_all_uses_uppercase_a() {
        assert_eq!(s(encode_delete_all()), "\x1b_Ga=d,d=A,q=2\x1b\\");
    }

    #[test]
    fn delete_visible_uses_lowercase_a() {
        assert_eq!(s(encode_delete_visible()), "\x1b_Ga=d,d=a,q=2\x1b\\");
    }

    /// Parses back-to-back `\x1bPtmux;...\x1b\\` DCS envelopes, returning
    /// `(raw_dcs_len, unwrapped_inner)` for each envelope.
    fn parse_tmux_dcs(mut data: &[u8]) -> Vec<(usize, Vec<u8>)> {
        let mut envs = Vec::new();
        while !data.is_empty() {
            assert!(
                data.starts_with(b"\x1bPtmux;"),
                "expected tmux DCS prefix, got {:?}",
                &data[..data.len().min(16)]
            );
            let mut i = 7;
            let mut inner = Vec::new();
            let mut closed = false;
            while i < data.len() {
                if data[i] == 0x1b {
                    assert!(i + 1 < data.len(), "truncated ESC inside DCS");
                    if data[i + 1] == 0x1b {
                        inner.push(0x1b);
                        i += 2;
                    } else if data[i + 1] == b'\\' {
                        i += 2;
                        closed = true;
                        break;
                    } else {
                        panic!("unescaped ESC followed by 0x{:02x} inside DCS", data[i + 1]);
                    }
                } else {
                    inner.push(data[i]);
                    i += 1;
                }
            }
            assert!(closed, "unclosed tmux DCS");
            envs.push((i, inner));
            data = &data[i..];
        }
        envs
    }

    #[test]
    fn tmux_wrap_chunks_large_transmit_virtual_bounds_every_dcs() {
        let raw_png = vec![0u8; 900_000];
        let payload = encode_transmit_virtual(19, &raw_png, 96, 32);
        let expected_chunks = (base64::engine::general_purpose::STANDARD.encode(&raw_png).len() + CHUNK - 1) / CHUNK;

        let (tty, path) = file_tty("large-virtual", true);
        tty.write(&payload).unwrap();
        let written = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let envs = parse_tmux_dcs(&written);
        assert_eq!(envs.len(), expected_chunks + 1, "one DCS per transmit chunk plus placement");
        let mut reconstructed = Vec::with_capacity(payload.len());
        for (wire_len, inner) in envs {
            assert!(wire_len < 8192, "DCS envelope {} bytes exceeds 8192 limit", wire_len);
            reconstructed.extend_from_slice(&inner);
        }
        assert_eq!(reconstructed, payload);
    }

    #[test]
    fn tmux_wrap_chunks_place_virtual_and_place_at_screen() {
        let pv = encode_place_virtual(7, 48, 16);
        let pv_envs = parse_tmux_dcs(&tmux_wrap_chunks(&pv));
        assert_eq!(pv_envs.len(), 2, "encode_place_virtual has 2 APCs -> 2 DCS envelopes");
        let pv_roundtrip: Vec<u8> = pv_envs.into_iter().flat_map(|(_, b)| b).collect();
        assert_eq!(pv_roundtrip, pv);

        let ps = encode_place_at_screen(3, 99, 56, 14, 10, 1);
        let ps_envs = parse_tmux_dcs(&tmux_wrap_chunks(&ps));
        assert_eq!(ps_envs.len(), 1, "encode_place_at_screen stays 1 atomic DCS envelope");
        assert_eq!(ps_envs[0].1, ps);
    }

    #[test]
    fn tmux_wrap_chunks_edge_cases() {
        // Multi-APC with trailing CSI suffix -> 3 DCS envelopes
        let trailing = b"\x1b_Ga=t;AA\x1b\\\x1b_Gm=0;BB\x1b\\\x1b[u";
        let t_envs = parse_tmux_dcs(&tmux_wrap_chunks(trailing));
        assert_eq!(t_envs.len(), 3);
        let t_rt: Vec<u8> = t_envs.into_iter().flat_map(|(_, b)| b).collect();
        assert_eq!(t_rt, trailing);

        // Prefix + multi-APC -> 3 DCS envelopes
        let prefixed = b"\x1b[s\x1b_Ga=t;AA\x1b\\\x1b_Gm=0;BB\x1b\\";
        let p_envs = parse_tmux_dcs(&tmux_wrap_chunks(prefixed));
        assert_eq!(p_envs.len(), 3);
        let p_rt: Vec<u8> = p_envs.into_iter().flat_map(|(_, b)| b).collect();
        assert_eq!(p_rt, prefixed);

        // Empty slice -> 1 empty DCS envelope
        let empty_envs = parse_tmux_dcs(&tmux_wrap_chunks(b""));
        assert_eq!(empty_envs.len(), 1);
        assert!(empty_envs[0].1.is_empty());

        // Unterminated second APC -> 2 DCS envelopes, exact round-trip
        let unterm = b"\x1b_Ga=t;AA\x1b\\\x1b_Gm=0;BB";
        let u_envs = parse_tmux_dcs(&tmux_wrap_chunks(unterm));
        assert_eq!(u_envs.len(), 2);
        let u_rt: Vec<u8> = u_envs.into_iter().flat_map(|(_, b)| b).collect();
        assert_eq!(u_rt, unterm);
    }
}
