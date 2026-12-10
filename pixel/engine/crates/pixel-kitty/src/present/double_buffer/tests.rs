use super::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::{Host, Output, Screen, Tty, Wrapper};

struct TestEnv(Vec<(&'static str, &'static str)>);
impl Vars for TestEnv {
    fn var(&self, key: &str) -> Option<String> {
        self.0.iter().find(|(k, _)| *k == key).map(|(_, v)| (*v).to_string())
    }
}

struct CaptureWriter(Arc<Mutex<Vec<Vec<u8>>>>);
impl io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().push(buf.to_vec());
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CaptureTty {
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
    cell: (u32, u32),
    screen: Screen,
    ack_replies: usize,
}

impl CaptureTty {
    fn new(cell: (u32, u32)) -> Self {
        Self {
            writes: Arc::new(Mutex::new(Vec::new())),
            cell,
            screen: Screen { cols: 320, rows: 100, cell: Some(cell) },
            ack_replies: 0,
        }
    }

    fn take_writes(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut *self.writes.lock().unwrap())
    }
}

impl Tty for CaptureTty {
    fn output(&self) -> io::Result<Output> {
        Ok(Output::new(Box::new(CaptureWriter(Arc::clone(&self.writes))), None))
    }
    fn read_reply(
        &mut self,
        _timeout_ms: u64,
        find: &mut dyn FnMut(&[u8]) -> Option<std::ops::Range<usize>>,
    ) -> io::Result<bool> {
        // Synthesize Herdr.app's real in-order Kitty a=q reply when the caller waits for an ACK ID.
        let last_write = self.writes.lock().unwrap().last().cloned().unwrap_or_default();
        if let Some(pos) = last_write.windows(5).rposition(|w| w == b"a=q,f") {
            let tail = &last_write[pos..];
            if let Some(i_pos) = tail.windows(3).position(|w| w == b",i=") {
                let digits: String = tail[i_pos + 3..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .map(|&b| b as char)
                    .collect();
                if let Ok(ack_id) = digits.parse::<u32>() {
                    let reply = format!("\x1b_Gi={ack_id};OK\x1b\\");
                    if find(reply.as_bytes()).is_some() {
                        self.ack_replies += 1;
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
    fn host_send(&mut self, _message: serde_json::Value) -> io::Result<()> {
        Ok(())
    }
    fn host(&self) -> Option<Host> {
        None
    }
    fn wrapper(&self) -> Wrapper {
        Wrapper::None
    }
    fn cell(&self) -> Option<(u32, u32)> {
        Some(self.cell)
    }
    fn screen(&self) -> Option<Screen> {
        Some(self.screen)
    }
}

// Faithful chunk-by-chunk simulator of Herdr.app's libghostty-vt + GPUI + herdr-core walls:
// 1. DECSET 2026 does NOT delay Kitty mutations; every chunk mutates live state immediately.
// 2. Chunk 1 (even m=1!) of a transmit targeting an existing image ID deletes that image
//    and its placements before chunks 2..N finish arriving.
// 3. File (t=f), shared-memory (t=s), and temp-file (t=t) transports are disabled/rejected.
// 4. Every flushed write burst and un-acked wire window must stay strictly below herdr-core's
//    ~3 MB broadcast truncation ceiling.
// 5. Herdr.app GPUI `prune_image_assets` (0x10178aa84) + ImageStorage (0x10021f258) evict
//    LRU images past 128 live images (minus ~20 chrome textures -> 108 budget) or 128 MiB RGBA.
const SIM_MAX_GPUI_IMAGES: usize = 108;
const SIM_MAX_GPUI_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone)]
struct SimImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    touched_order: u64,
}

#[derive(Clone, Copy)]
struct SimPlacement {
    id: u32,
    x: u32,
    y: u32,
    cols: Option<u32>,
    rows: Option<u32>,
    z: i32,
    order: u64,
}

struct LibGhosttyVtSim {
    cell: (u32, u32),
    images: HashMap<u32, SimImage>,
    placements: Vec<SimPlacement>,
    loading: Option<(HashMap<String, String>, String)>,
    cursor: (u32, u32),
    order: u64,
    disallowed_medium_seen: bool,
    uncompressed_seen: bool,
    max_flush_bytes: usize,
    cur_unacked_bytes: usize,
    max_unacked_bytes: usize,
    ack_queries_seen: usize,
    peak_live_images: usize,
    peak_live_bytes: usize,
    lru_evictions: usize,
    blank_transitions: usize,
    chunks_processed: usize,
}

impl LibGhosttyVtSim {
    fn new(cell: (u32, u32)) -> Self {
        Self {
            cell,
            images: HashMap::new(),
            placements: Vec::new(),
            loading: None,
            cursor: (1, 1),
            order: 0,
            disallowed_medium_seen: false,
            uncompressed_seen: false,
            max_flush_bytes: 0,
            cur_unacked_bytes: 0,
            max_unacked_bytes: 0,
            ack_queries_seen: 0,
            peak_live_images: 0,
            peak_live_bytes: 0,
            lru_evictions: 0,
            blank_transitions: 0,
            chunks_processed: 0,
        }
    }

    fn feed_flush(&mut self, bytes: &[u8], must_cover: Option<(u32, u32)>) {
        self.max_flush_bytes = self.max_flush_bytes.max(bytes.len());
        self.cur_unacked_bytes += bytes.len();
        self.max_unacked_bytes = self.max_unacked_bytes.max(self.cur_unacked_bytes);
        let mut at = 0usize;
        while at + 1 < bytes.len() {
            if bytes[at] != 0x1b {
                at += 1;
                continue;
            }
            match bytes[at + 1] {
                b'[' => {
                    let start = at + 2;
                    let end = bytes[start..]
                        .iter()
                        .position(|b| (0x40..=0x7e).contains(b))
                        .map_or(bytes.len(), |n| start + n);
                    if bytes.get(end) == Some(&b'H') {
                        let params = std::str::from_utf8(&bytes[start..end]).unwrap_or("");
                        let mut parts = params.split(';').map(|p| p.parse::<u32>().unwrap_or(1).max(1));
                        self.cursor = (parts.next().unwrap_or(1), parts.next().unwrap_or(1));
                    }
                    at = end + 1;
                }
                b'_' => {
                    let start = at + 2;
                    let Some(len) = bytes[start..].windows(2).position(|w| w == b"\x1b\\") else {
                        break;
                    };
                    if let Some(body) = bytes[start..start + len].strip_prefix(b"G") {
                        self.exec_kitty_chunk(std::str::from_utf8(body).unwrap_or(""));
                        self.chunks_processed += 1;
                        if let Some((cov_w, cov_h)) = must_cover
                            && !self.region_fully_covered(cov_w, cov_h)
                        {
                            self.blank_transitions += 1;
                        }
                    }
                    at = start + len + 2;
                }
                _ => at += 2,
            }
        }
    }

    fn exec_kitty_chunk(&mut self, body: &str) {
        let (head, payload) = body.split_once(';').unwrap_or((body, ""));
        let keys: HashMap<String, String> = head
            .split(',')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let more = keys.get("m").is_some_and(|m| m == "1");

        if self.loading.is_none() {
            let action = keys.get("a").map_or("t", String::as_str);
            if action == "q" {
                self.ack_queries_seen += 1;
                self.cur_unacked_bytes = 0;
                return;
            }
            if matches!(action, "t" | "T") {
                let medium = keys.get("t").map_or("d", String::as_str);
                if medium != "d" {
                    self.disallowed_medium_seen = true;
                    return;
                }
                if keys.get("o").map(String::as_str) != Some("z") {
                    self.uncompressed_seen = true;
                }
                // Herdr.app's libghostty-vt deletes any existing image with the same ID
                // immediately on chunk 1 (m=1), BEFORE remaining chunks arrive!
                let id: u32 = keys.get("i").and_then(|v| v.parse().ok()).unwrap_or(0);
                if id > 0 {
                    self.images.remove(&id);
                    self.placements.retain(|p| p.id != id);
                }
            }
            if more {
                self.loading = Some((keys, payload.to_string()));
                return;
            }
            self.finish_command(&keys, payload);
        } else {
            let (first_keys, mut gathered) = self.loading.take().unwrap();
            gathered.push_str(payload);
            if more {
                self.loading = Some((first_keys, gathered));
                return;
            }
            self.finish_command(&first_keys, &gathered);
        }
    }

    fn finish_command(&mut self, keys: &HashMap<String, String>, payload: &str) {
        match keys.get("a").map_or("t", String::as_str) {
            "t" => self.store_image(keys, payload),
            "T" => {
                self.store_image(keys, payload);
                self.place_image(keys);
            }
            "p" => self.place_image(keys),
            "d" => self.delete_images(keys),
            _ => {}
        }
    }

    fn store_image(&mut self, keys: &HashMap<String, String>, payload: &str) {
        let id: u32 = keys.get("i").and_then(|v| v.parse().ok()).unwrap_or(0);
        let width: u32 = keys.get("s").and_then(|v| v.parse().ok()).unwrap_or(0);
        let height: u32 = keys.get("v").and_then(|v| v.parse().ok()).unwrap_or(0);
        let Ok(decoded) = BASE64.decode(payload) else {
            return;
        };
        let rgba = if keys.get("o").map(String::as_str) == Some("z") {
            miniz_oxide::inflate::decompress_to_vec_zlib(&decoded).unwrap_or_default()
        } else {
            decoded
        };
        self.order += 1;
        let touched_order = self.order;
        self.images.insert(id, SimImage { width, height, rgba, touched_order });
        let total_bytes: usize = self.images.values().map(|img| img.rgba.len()).sum();
        self.peak_live_images = self.peak_live_images.max(self.images.len());
        self.peak_live_bytes = self.peak_live_bytes.max(total_bytes);
        while self.images.len() > SIM_MAX_GPUI_IMAGES
            || self.images.values().map(|img| img.rgba.len()).sum::<usize>() > SIM_MAX_GPUI_BYTES
        {
            let oldest_id = self
                .images
                .iter()
                .filter(|(k, _)| **k != id)
                .min_by_key(|(_, v)| v.touched_order)
                .map(|(k, _)| *k);
            let Some(evict_id) = oldest_id else { break };
            self.images.remove(&evict_id);
            self.placements.retain(|p| p.id != evict_id);
            self.lru_evictions += 1;
        }
    }

    fn place_image(&mut self, keys: &HashMap<String, String>) {
        let id: u32 = keys.get("i").and_then(|v| v.parse().ok()).unwrap_or(0);
        if !self.images.contains_key(&id) {
            return;
        }
        let z: i32 = keys.get("z").and_then(|v| v.parse().ok()).unwrap_or(0);
        let ox: u32 = keys.get("X").and_then(|v| v.parse().ok()).unwrap_or(0);
        let oy: u32 = keys.get("Y").and_then(|v| v.parse().ok()).unwrap_or(0);
        let cols: Option<u32> = keys.get("c").and_then(|v| v.parse().ok());
        let rows: Option<u32> = keys.get("r").and_then(|v| v.parse().ok());
        let x = (self.cursor.1.saturating_sub(1)) * self.cell.0 + ox;
        let y = (self.cursor.0.saturating_sub(1)) * self.cell.1 + oy;
        self.order += 1;
        self.placements.push(SimPlacement { id, x, y, cols, rows, z, order: self.order });
    }

    fn delete_images(&mut self, keys: &HashMap<String, String>) {
        let d = keys.get("d").map_or("a", String::as_str);
        let id: u32 = keys.get("i").and_then(|v| v.parse().ok()).unwrap_or(0);
        match d {
            "a" | "A" => {
                self.placements.clear();
                if d == "A" {
                    self.images.clear();
                }
            }
            "i" | "I" => {
                self.placements.retain(|p| p.id != id);
                if d == "I" {
                    self.images.remove(&id);
                }
            }
            _ => {}
        }
    }

    fn placement_dest_size(&self, p: &SimPlacement, img: &SimImage) -> (u32, u32) {
        let dw = p.cols.map_or(img.width, |c| c * self.cell.0);
        let dh = p.rows.map_or(img.height, |r| r * self.cell.1);
        (dw, dh)
    }

    fn region_fully_covered(&self, w: u32, h: u32) -> bool {
        if w == 0 || h == 0 {
            return true;
        }
        let step_x = (w / 32).max(1);
        let step_y = (h / 32).max(1);
        let mut ys: Vec<u32> = (0..h).step_by(step_y as usize).collect();
        if *ys.last().unwrap() != h - 1 {
            ys.push(h - 1);
        }
        let mut xs: Vec<u32> = (0..w).step_by(step_x as usize).collect();
        if *xs.last().unwrap() != w - 1 {
            xs.push(w - 1);
        }
        for &y in &ys {
            for &x in &xs {
                let covered = self.placements.iter().any(|p| {
                    self.images.get(&p.id).is_some_and(|img| {
                        let (dw, dh) = self.placement_dest_size(p, img);
                        x >= p.x && x < p.x + dw && y >= p.y && y < p.y + dh
                    })
                });
                if !covered {
                    return false;
                }
            }
        }
        true
    }

    fn render_canvas(&self, w: u32, h: u32) -> Vec<u8> {
        let mut out = vec![0u8; (w * h * 4) as usize];
        let mut sorted = self.placements.clone();
        sorted.sort_by_key(|p| (p.z, p.order));
        for p in sorted {
            let Some(img) = self.images.get(&p.id) else {
                continue;
            };
            let (dw, dh) = self.placement_dest_size(&p, img);
            if dw == 0 || dh == 0 || img.width == 0 || img.height == 0 {
                continue;
            }
            for ry in 0..dh {
                let dy = p.y + ry;
                if dy >= h {
                    break;
                }
                let sy = ((u64::from(ry) * u64::from(img.height)) / u64::from(dh)) as u32;
                let copy_w = dw.min(w.saturating_sub(p.x));
                let src_row = (sy * img.width * 4) as usize;
                let dst_start = ((dy * w + p.x) * 4) as usize;
                for rx in 0..copy_w {
                    let sx = ((u64::from(rx) * u64::from(img.width)) / u64::from(dw)) as usize;
                    let s = &img.rgba[src_row + sx * 4..src_row + sx * 4 + 4];
                    let d = &mut out[dst_start + rx as usize * 4..dst_start + rx as usize * 4 + 4];
                    let sa = u32::from(s[3]);
                    if sa == 255 {
                        d.copy_from_slice(s);
                    } else if sa > 0 {
                        let da = u32::from(d[3]);
                        let inv_sa = 255 - sa;
                        let out_a = sa + (da * inv_sa + 127) / 255;
                        if out_a > 0 {
                            for c in 0..3 {
                                let num = u32::from(s[c]) * sa + (u32::from(d[c]) * da * inv_sa + 127) / 255;
                                d[c] = ((num + out_a / 2) / out_a).min(255) as u8;
                            }
                            d[3] = out_a.min(255) as u8;
                        }
                    }
                }
            }
        }
        out
    }
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 32) as u32
    }
    fn range(&mut self, lo: u32, hi: u32) -> u32 {
        lo + self.next() % (hi - lo + 1)
    }
}

fn whole_frame<'a>(canvas: &'a Canvas, premultiplied: bool) -> Frame<'a> {
    Frame {
        canvas,
        premultiplied,
        changed: &[],
        opaque: &[],
        ui_over_surfaces: &[],
        layers: &[],
        surfaces: None,
    }
}

fn make_solid_canvas(w: u32, h: u32, color: [u8; 4]) -> Canvas {
    let mut c = Canvas::new(w, h);
    for px in c.pixels.chunks_exact_mut(4) {
        px.copy_from_slice(&color);
    }
    c
}

fn paint_rect(canvas: &mut Canvas, rect: Rect, color: [u8; 4]) {
    let clamped = rect.clamped(canvas.width, canvas.height);
    for y in clamped.y..clamped.y + clamped.h {
        for x in clamped.x..clamped.x + clamped.w {
            let off = ((y * canvas.width + x) * 4) as usize;
            canvas.pixels[off..off + 4].copy_from_slice(&color);
        }
    }
}

fn clone_canvas(src: &Canvas) -> Canvas {
    let mut dst = Canvas::new(src.width, src.height);
    dst.pixels.copy_from_slice(&src.pixels);
    dst
}

fn fill_noisy_canvas(w: u32, h: u32, seed: u64) -> Canvas {
    let mut c = Canvas::new(w, h);
    let mut rng = Lcg(seed);
    for px in c.pixels.chunks_exact_mut(4) {
        let v = rng.next();
        px[0] = (v & 0xff) as u8;
        px[1] = ((v >> 8) & 0xff) as u8;
        px[2] = ((v >> 16) & 0xff) as u8;
        px[3] = 255;
    }
    c
}

#[test]
fn auto_selects_double_buffer_only_for_inline_herdr_and_leaves_rex_untouched() {
    let herdr_env = TestEnv(vec![("HC_TERMINAL_ID", "t17n"), ("TERM_PROGRAM", "ghostty")]);
    assert!(is_herdr_terminal(&herdr_env));
    let rex_env = TestEnv(vec![("TERM_PROGRAM", "rex")]);
    assert!(!is_herdr_terminal(&rex_env));

    let mut tty = CaptureTty::new((14, 28));
    let herdr_kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t17n"), ("TERMINAL_BROWSER_FRAMES", "inline")]),
    )
    .unwrap();
    assert_eq!(herdr_kitty.present, super::super::Presenter::DoubleBuffer);

    let forced_kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![
            ("TERMINAL_BROWSER_FRAMES", "inline"),
            ("TERMINAL_BROWSER_PRESENT", "double-buffer"),
        ]),
    )
    .unwrap();
    assert_eq!(forced_kitty.present, super::super::Presenter::DoubleBuffer);

    assert_eq!(
        super::super::select(None, false, super::super::Identity::Rex, false),
        super::super::Presenter::Patched
    );
}

#[test]
fn simulator_catches_real_herdr_black_flash_on_same_id_overwrite() {
    let mut sim = LibGhosttyVtSim::new((14, 28));
    let c1 = make_solid_canvas(256, 256, [180, 200, 255, 255]);
    let c2 = fill_noisy_canvas(256, 256, 7);
    let f1 = crate::kitty::kitty_transmit(1, 256, 256, &c1.pixels);
    sim.feed_flush(&f1, None);
    assert!(sim.region_fully_covered(256, 256));

    let f2 = crate::kitty::kitty_transmit(1, 256, 256, &c2.pixels);
    sim.feed_flush(&f2, Some((256, 256)));
    assert!(
        sim.blank_transitions > 0,
        "same-ID multi-chunk overwrite MUST trigger a blank transition in LibGhosttyVtSim"
    );
}

#[test]
fn closing_overlay_reverts_to_base_with_zero_upload_bytes_and_exact_pixels() {
    let cell = (14, 28);
    let mut tty = CaptureTty::new(cell);
    let mut kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t17n"), ("TERMINAL_BROWSER_FRAMES", "inline")]),
    )
    .unwrap();
    let _ = tty.take_writes();

    let mut sim = LibGhosttyVtSim::new(cell);
    // Noisy 5K-like slot background so any full-slot re-upload would cost > 1 MB!
    let base_canvas = fill_noisy_canvas(1120, 560, 0xFACE_B00C);
    kitty.draw(&mut tty, whole_frame(&base_canvas, false)).unwrap();
    for flush in tty.take_writes() {
        sim.feed_flush(&flush, None);
    }
    assert_eq!(sim.render_canvas(1120, 560), base_canvas.pixels);

    // Open a small hover dropdown overlay on top of the noisy background.
    let mut hover_canvas = clone_canvas(&base_canvas);
    paint_rect(&mut hover_canvas, Rect { x: 140, y: 56, w: 280, h: 112 }, [255, 255, 255, 255]);
    kitty.draw(&mut tty, whole_frame(&hover_canvas, false)).unwrap();
    let open_writes = tty.take_writes();
    let open_bytes: usize = open_writes.iter().map(Vec::len).sum();
    for flush in &open_writes {
        sim.feed_flush(flush, Some((1120, 560)));
    }
    assert_eq!(sim.render_canvas(1120, 560), hover_canvas.pixels);
    assert!(open_bytes < 50_000, "small hover overlay should be tiny, got {open_bytes} bytes");

    // Close the dropdown: canvas matches base again -> MUST emit ONLY a=d (zero a=t uploads!).
    kitty.draw(&mut tty, whole_frame(&base_canvas, false)).unwrap();
    let close_writes = tty.take_writes();
    let close_bytes: usize = close_writes.iter().map(Vec::len).sum();
    for flush in &close_writes {
        sim.feed_flush(flush, Some((1120, 560)));
    }
    assert_eq!(sim.blank_transitions, 0);
    assert_eq!(sim.render_canvas(1120, 560), base_canvas.pixels);
    assert!(
        close_bytes < 512,
        "closing overlay back to base should delete overlay only (<512 B), got {close_bytes} bytes"
    );
}

#[test]
fn semi_transparent_chrome_text_never_ghosts_over_stale_base() {
    let cell = (14, 28);
    let mut tty = CaptureTty::new(cell);
    let mut kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t17n"), ("TERMINAL_BROWSER_FRAMES", "inline")]),
    )
    .unwrap();
    let _ = tty.take_writes();

    let mut sim = LibGhosttyVtSim::new(cell);
    // Simulate terminal-browser's tab bar: transparent background (a=0) with anti-aliased title text!
    let mut c1 = Canvas::new(560, 280);
    paint_rect(&mut c1, Rect { x: 0, y: 56, w: 560, h: 224 }, [240, 240, 250, 255]);
    paint_rect(&mut c1, Rect { x: 200, y: 10, w: 120, h: 16 }, [220, 220, 230, 180]);
    kitty.draw(&mut tty, whole_frame(&c1, false)).unwrap();
    for flush in tty.take_writes() {
        sim.feed_flush(&flush, None);
    }
    assert_eq!(sim.render_canvas(560, 280), c1.pixels);

    // Title changes inside the transparent top bar (only a small sub-rect of the slot!).
    // Must replace the base tile rather than placing a transparent overlay over old text!
    let mut c2 = Canvas::new(560, 280);
    paint_rect(&mut c2, Rect { x: 0, y: 56, w: 560, h: 224 }, [240, 240, 250, 255]);
    paint_rect(&mut c2, Rect { x: 220, y: 12, w: 90, h: 14 }, [255, 255, 255, 200]);
    kitty.draw(&mut tty, whole_frame(&c2, false)).unwrap();
    for flush in tty.take_writes() {
        sim.feed_flush(&flush, Some((560, 280)));
    }
    assert_eq!(sim.blank_transitions, 0);
    assert_eq!(
        sim.render_canvas(560, 280),
        c2.pixels,
        "semi-transparent chrome text must not ghost over old title pixels"
    );
}

#[test]
fn l_shaped_corner_glow_splits_into_two_tiny_strips_instead_of_reuploading_noisy_corner() {
    let cell = (14, 28);
    let mut tty = CaptureTty::new(cell);
    let mut kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t17n"), ("TERMINAL_BROWSER_FRAMES", "inline")]),
    )
    .unwrap();
    let _ = tty.take_writes();

    let mut sim = LibGhosttyVtSim::new(cell);
    // 1120x476 single noisy corner tile (~2.13 MB raw, ~1.5 MB compressed if full tile uploaded).
    let base_canvas = fill_noisy_canvas(1120, 476, 0xC0DE_1234);
    kitty.draw(&mut tty, whole_frame(&base_canvas, false)).unwrap();
    for flush in tty.take_writes() {
        sim.feed_flush(&flush, None);
    }
    assert_eq!(sim.render_canvas(1120, 476), base_canvas.pixels);

    // Paint an L-shaped agent glow on the top 28px and right 28px edges, with a constant 4px
    // transparent window-padding margin on the right edge (matching terminal-browser window.padding=on).
    let mut padded_base = clone_canvas(&base_canvas);
    paint_rect(&mut padded_base, Rect { x: 1120 - 4, y: 0, w: 4, h: 476 }, [0, 0, 0, 0]);
    kitty.draw(&mut tty, whole_frame(&padded_base, false)).unwrap();
    for flush in tty.take_writes() {
        sim.feed_flush(&flush, Some((1120, 476)));
    }
    let mut glow_canvas = clone_canvas(&padded_base);
    paint_rect(&mut glow_canvas, Rect { x: 0, y: 0, w: 1120 - 4, h: 28 }, [140, 80, 255, 255]);
    paint_rect(&mut glow_canvas, Rect { x: 1120 - 28, y: 0, w: 24, h: 476 }, [140, 80, 255, 255]);
    kitty.draw(&mut tty, whole_frame(&glow_canvas, false)).unwrap();
    let glow_writes = tty.take_writes();
    let glow_bytes: usize = glow_writes.iter().map(Vec::len).sum();
    for flush in &glow_writes {
        sim.feed_flush(flush, Some((1120, 476)));
    }
    assert_eq!(sim.blank_transitions, 0);
    assert_eq!(sim.render_canvas(1120, 476), glow_canvas.pixels);
    assert!(
        glow_bytes < 50_000,
        "L-shaped border glow with transparent padding should still split into 2 tiny strips (<50 KB), got {glow_bytes} bytes"
    );
}

#[test]
fn property_zero_blank_transitions_and_exact_pixels_across_120_randomized_sequences() {
    let cell = (14, 28);
    let mut tty = CaptureTty::new(cell);
    let mut kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t17n"), ("TERMINAL_BROWSER_FRAMES", "inline")]),
    )
    .unwrap();
    let _ = tty.take_writes();

    let mut sim = LibGhosttyVtSim::new(cell);
    let mut rng = Lcg(0xA1E3_3700_u64);
    let mut canvas = make_solid_canvas(640, 420, [215, 225, 250, 255]);

    kitty.draw(&mut tty, whole_frame(&canvas, false)).unwrap();
    for flush in tty.take_writes() {
        sim.feed_flush(&flush, None);
    }
    assert_eq!(sim.render_canvas(canvas.width, canvas.height), canvas.pixels);

    let mut base_snapshot = clone_canvas(&canvas);
    for step in 0..120u32 {
        let mode = rng.next() % 12;
        if mode == 0 {
            // Viewport resize (rebuilds slot grid, retires all prior base + overlay IDs).
            let nw = rng.range(240, 960);
            let nh = rng.range(180, 640);
            let bg = [
                rng.range(60, 240) as u8,
                rng.range(60, 240) as u8,
                rng.range(60, 240) as u8,
                255,
            ];
            canvas = make_solid_canvas(nw, nh, bg);
            base_snapshot = clone_canvas(&canvas);
            kitty.draw(&mut tty, whole_frame(&canvas, false)).unwrap();
            for flush in tty.take_writes() {
                sim.feed_flush(&flush, None);
            }
            assert_eq!(sim.render_canvas(canvas.width, canvas.height), canvas.pixels);
            continue;
        }

        if mode == 1 {
            // Revert back to base snapshot (exercises pure overlay-delete revert path).
            canvas = clone_canvas(&base_snapshot);
        } else if mode == 2 {
            // Full navigation repaint.
            let bg = [
                rng.range(80, 250) as u8,
                rng.range(80, 250) as u8,
                rng.range(80, 250) as u8,
                255,
            ];
            canvas = make_solid_canvas(canvas.width, canvas.height, bg);
            base_snapshot = clone_canvas(&canvas);
        } else if mode == 3 {
            // L-shaped border pulse.
            let c = [rng.range(100, 255) as u8, 90, 255, 255];
            let (w, h) = (canvas.width, canvas.height);
            paint_rect(&mut canvas, Rect { x: 0, y: 0, w, h: 16 }, c);
            paint_rect(&mut canvas, Rect { x: w.saturating_sub(16), y: 0, w: 16, h }, c);
        } else {
            // 1..3 hover/dropdown/text dirty rects of varying sizes.
            let rects = rng.range(1, 3);
            for _ in 0..rects {
                let rw = rng.range(12, canvas.width.max(12));
                let rh = rng.range(12, canvas.height.max(12));
                let rx = rng.range(0, canvas.width.saturating_sub(rw));
                let ry = rng.range(0, canvas.height.saturating_sub(rh));
                let c = [
                    rng.range(40, 255) as u8,
                    rng.range(40, 255) as u8,
                    rng.range(40, 255) as u8,
                    255,
                ];
                paint_rect(&mut canvas, Rect { x: rx, y: ry, w: rw, h: rh }, c);
            }
        }

        let premul = (step % 7) == 0;
        kitty.draw(&mut tty, whole_frame(&canvas, premul)).unwrap();
        let writes = tty.take_writes();
        for flush in &writes {
            sim.feed_flush(flush, Some((canvas.width, canvas.height)));
        }
        assert_eq!(sim.blank_transitions, 0, "blank transition detected at step {step}");
        assert!(!sim.disallowed_medium_seen, "non-inline transport at step {step}");
        assert!(!sim.uncompressed_seen, "uncompressed payload at step {step}");
        assert_eq!(sim.lru_evictions, 0, "GPUI LRU eviction at step {step}");
        assert!(sim.peak_live_images <= 80, "peak live images {} exceeded safe cap", sim.peak_live_images);
        assert_eq!(sim.render_canvas(canvas.width, canvas.height), canvas.pixels, "pixel mismatch at step {step}");
    }
    assert!(sim.chunks_processed > 50);
    assert!(sim.images.len() <= 72, "live image leak: {}", sim.images.len());
}

#[test]
fn five_k_viewport_stays_below_herdr_gpui_128_image_cache_and_enforces_ack_backpressure() {
    let cell = (14, 28);
    let mut tty = CaptureTty::new(cell);
    let mut kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t17n"), ("TERMINAL_BROWSER_FRAMES", "inline")]),
    )
    .unwrap();
    let _ = tty.take_writes();

    let mut sim = LibGhosttyVtSim::new(cell);
    let mut canvas = make_solid_canvas(4480, 2800, [210, 220, 250, 255]);
    // Put incompressible noise in the right-hand hero column to stress burst limits & a=q backpressure.
    let mut rng = Lcg(0x5A5A_5A5A);
    for y in 0..1400u32 {
        for x in 3360..4480u32 {
            let off = ((y * 4480 + x) * 4) as usize;
            let v = rng.next();
            canvas.pixels[off] = (v & 0xff) as u8;
            canvas.pixels[off + 1] = ((v >> 8) & 0xff) as u8;
            canvas.pixels[off + 2] = ((v >> 16) & 0xff) as u8;
            canvas.pixels[off + 3] = 255;
        }
    }

    // Initial full 5K paint must split across ACK-gated batches with zero LRU eviction.
    kitty.draw(&mut tty, whole_frame(&canvas, false)).unwrap();
    for flush in tty.take_writes() {
        sim.feed_flush(&flush, None);
    }
    assert_eq!(sim.lru_evictions, 0);
    assert!(sim.ack_queries_seen >= 2, "multi-batch 5K noisy frame must emit a=q barriers");
    assert!(tty.ack_replies >= 1, "must wait on intermediate a=q replies");
    assert!(
        sim.max_unacked_bytes < 2_500_000,
        "unacked wire window {} approached herdr-core 3 MB cap",
        sim.max_unacked_bytes
    );
    assert!(sim.peak_live_images <= 80, "peak live images {} exceeded cap", sim.peak_live_images);
    assert!(sim.peak_live_bytes <= SIM_MAX_GPUI_BYTES);

    // Rapid hover + perimeter glow cycles over 5K viewport.
    for step in 0..20u32 {
        let mut frame = clone_canvas(&canvas);
        paint_rect(
            &mut frame,
            Rect { x: 1600 + (step % 3) * 180, y: 112, w: 140, h: 56 },
            [120, 80, 240, 255],
        );
        paint_rect(&mut frame, Rect { x: 0, y: 84, w: 4480, h: 28 }, [140 + (step as u8 * 4), 80, 255, 255]);
        paint_rect(&mut frame, Rect { x: 4480 - 28, y: 84, w: 28, h: 2716 }, [140 + (step as u8 * 4), 80, 255, 255]);
        kitty.draw(&mut tty, whole_frame(&frame, false)).unwrap();
        for flush in tty.take_writes() {
            sim.feed_flush(&flush, Some((4480, 2800)));
        }
        assert_eq!(sim.blank_transitions, 0, "blank transition at 5K hover step {step}");
        assert_eq!(sim.lru_evictions, 0, "LRU eviction at 5K hover step {step}");
    }
    assert!(sim.peak_live_images <= 80);
    assert!(sim.max_unacked_bytes < 2_500_000);
}

#[test]
fn static_semitransparent_border_stays_overlay_and_keeps_wire_bytes_tiny() {
    let cell = (14, 28);
    let mut tty = CaptureTty::new(cell);
    let mut kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t168"), ("TERMINAL_BROWSER_FRAMES", "inline")]),
    )
    .unwrap();
    let _ = tty.take_writes();

    // 1120x420 noisy corner tile with a static 1px a=64 window border at x=1110 and y=416
    // plus transparent outer padding (reproducing hetzner-devbox pos=(86, 241) verbatim).
    let (w, h) = (1120u32, 420u32);
    let mut base = Canvas::new(w, h);
    let mut rng = Lcg(0xCAFE_BABE);
    for y in 0..416u32 {
        for x in 0..1110u32 {
            let off = ((y * w + x) * 4) as usize;
            let v = rng.next();
            base.pixels[off] = (v & 0xff) as u8;
            base.pixels[off + 1] = ((v >> 8) & 0xff) as u8;
            base.pixels[off + 2] = ((v >> 16) & 0xff) as u8;
            base.pixels[off + 3] = 255;
        }
    }
    for y in 0..417u32 {
        let off = ((y * w + 1110) * 4) as usize;
        base.pixels[off..off + 4].copy_from_slice(&[231, 235, 243, 64]);
    }
    for x in 0..1111u32 {
        let off = ((416 * w + x) * 4) as usize;
        base.pixels[off..off + 4].copy_from_slice(&[231, 235, 243, 64]);
    }

    let mut sim = LibGhosttyVtSim::new(cell);
    kitty.draw(&mut tty, whole_frame(&base, false)).unwrap();
    let base_writes = tty.take_writes();
    let base_wire: usize = base_writes.iter().map(Vec::len).sum();
    for flush in &base_writes {
        sim.feed_flush(flush, None);
    }
    assert!(base_wire > 500_000, "noisy base tile should be >500 KB, got {base_wire}");
    assert_eq!(sim.render_canvas(w, h), base.pixels);

    // Pulse opaque L-shaped AgentGlow strictly inside the a=64 border (same cell as x=1110 and y=416!).
    let mut glow = clone_canvas(&base);
    paint_rect(&mut glow, Rect { x: 1106, y: 0, w: 4, h: 416 }, [120, 170, 255, 255]);
    paint_rect(&mut glow, Rect { x: 0, y: 412, w: 1110, h: 4 }, [120, 170, 255, 255]);

    kitty.draw(&mut tty, whole_frame(&glow, false)).unwrap();
    let glow_writes = tty.take_writes();
    let glow_wire: usize = glow_writes.iter().map(Vec::len).sum();
    for flush in &glow_writes {
        sim.feed_flush(flush, Some((w, h)));
    }
    assert_eq!(sim.blank_transitions, 0);
    assert!(
        glow_wire < 20_000,
        "L-shaped opaque glow next to unchanged a=64 border must stay a tiny overlay (<20 KB), got {glow_wire} B"
    );
    assert_eq!(
        sim.render_canvas(w, h),
        glow.pixels,
        "static a=64 border must not double-blend under SrcOver"
    );

    // Turning glow back off must upload 0 bytes (delete overlays only) and restore base bit-identically.
    kitty.draw(&mut tty, whole_frame(&base, false)).unwrap();
    let off_writes = tty.take_writes();
    let off_wire: usize = off_writes.iter().map(Vec::len).sum();
    for flush in &off_writes {
        sim.feed_flush(flush, Some((w, h)));
    }
    assert!(off_wire < 512, "restoring base should only delete overlays, got {off_wire} B");
    assert_eq!(sim.render_canvas(w, h), base.pixels);

    // 3-sided U-shape (top glow + right glow + left dropdown shadow) must decompose into 3 tiny overlays
    // instead of promoting the entire noisy corner tile to ReplaceBase.
    let mut u_shape = clone_canvas(&base);
    paint_rect(&mut u_shape, Rect { x: 0, y: 28, w: 1110, h: 16 }, [120, 170, 255, 255]);
    paint_rect(&mut u_shape, Rect { x: 1104, y: 28, w: 6, h: 388 }, [120, 170, 255, 255]);
    paint_rect(&mut u_shape, Rect { x: 0, y: 168, w: 126, h: 248 }, [245, 245, 250, 255]);

    kitty.draw(&mut tty, whole_frame(&u_shape, false)).unwrap();
    let u_writes = tty.take_writes();
    let u_wire: usize = u_writes.iter().map(Vec::len).sum();
    for flush in &u_writes {
        sim.feed_flush(flush, Some((w, h)));
    }
    assert_eq!(sim.blank_transitions, 0);
    assert!(
        u_wire < 30_000,
        "3-sided U-shape must split into 3 tiny overlays (<30 KB), got {u_wire} B"
    );
    assert_eq!(sim.render_canvas(w, h), u_shape.pixels);
}

#[test]
fn multi_dpi_cell_span_eliminates_tile_gaps_across_mismatched_herdr_clients() {
    // Sender runs on mbp (9x18 cells, 160x48 = 1440x864); viewer is a 5K Mac (14x28 cells, 160x48 = 2240x1344).
    let sender_cell = (9, 18);
    let viewer_cell = (14, 28);
    let (cols, rows) = (160u32, 48u32);
    let (src_w, src_h) = (cols * sender_cell.0, rows * sender_cell.1);
    let (dst_w, dst_h) = (cols * viewer_cell.0, rows * viewer_cell.1);

    let mut tty = CaptureTty::new(sender_cell);
    tty.screen = Screen { cols, rows, cell: Some(sender_cell) };
    let mut kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t99"), ("TERMINAL_BROWSER_FRAMES", "inline")]),
    )
    .unwrap();
    let _ = tty.take_writes();

    let mut sim = LibGhosttyVtSim::new(viewer_cell);
    let mut canvas = make_solid_canvas(src_w, src_h, [220, 230, 250, 255]);
    kitty.draw(&mut tty, whole_frame(&canvas, false)).unwrap();
    for flush in tty.take_writes() {
        sim.feed_flush(&flush, None);
    }

    assert!(
        sim.placements.iter().all(|p| p.cols.is_some() && p.rows.is_some()),
        "every cell-aligned DoubleBuffer placement must emit c,r cell spans"
    );
    assert!(
        sim.region_fully_covered(dst_w, dst_h),
        "5K viewer ({dst_w}x{dst_h}) must have zero gaps when viewing mbp ({src_w}x{src_h}) tiles"
    );
    let rendered = sim.render_canvas(dst_w, dst_h);
    let gap_pixels = rendered.chunks_exact(4).filter(|px| px[3] != 255).count();
    assert_eq!(gap_pixels, 0, "multi-DPI render left {gap_pixels} uncovered gap pixels");

    // Hover overlay must also scale cleanly with zero gaps and zero blank transitions.
    paint_rect(&mut canvas, Rect { x: 270, y: 108, w: 360, h: 180 }, [110, 80, 240, 255]);
    kitty.draw(&mut tty, whole_frame(&canvas, false)).unwrap();
    for flush in tty.take_writes() {
        sim.feed_flush(&flush, Some((dst_w, dst_h)));
    }
    assert_eq!(sim.blank_transitions, 0);
    let rendered2 = sim.render_canvas(dst_w, dst_h);
    assert_eq!(rendered2.chunks_exact(4).filter(|px| px[3] != 255).count(), 0);
}

#[test]
fn premature_herdr_core_da1_reply_still_selects_double_buffer_and_parses_acks() {
    struct PrematureDa1Tty {
        inner: CaptureTty,
    }
    impl Tty for PrematureDa1Tty {
        fn output(&self) -> io::Result<Output> {
            self.inner.output()
        }
        fn read_reply(
            &mut self,
            timeout_ms: u64,
            find: &mut dyn FnMut(&[u8]) -> Option<std::ops::Range<usize>>,
        ) -> io::Result<bool> {
            // Simulate herdr-core 0.1.20 answering DA1 before Herdr.app replies to probes.
            if find(b"\x1b[?62;22c").is_some() {
                return Ok(true);
            }
            self.inner.read_reply(timeout_ms, find)
        }
        fn host_send(&mut self, message: serde_json::Value) -> io::Result<()> {
            self.inner.host_send(message)
        }
        fn host(&self) -> Option<Host> {
            self.inner.host()
        }
        fn wrapper(&self) -> Wrapper {
            self.inner.wrapper()
        }
        fn cell(&self) -> Option<(u32, u32)> {
            self.inner.cell()
        }
        fn screen(&self) -> Option<Screen> {
            self.inner.screen()
        }
    }

    let mut tty = PrematureDa1Tty { inner: CaptureTty::new((14, 28)) };
    let mut kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t168"), ("HC_TERMINAL_SOCKET", "/run/user/1000/herdr-core/default.sock")]),
    )
    .unwrap();
    assert_eq!(kitty.transport, crate::FrameTransport::Inline);
    assert_eq!(kitty.present, crate::present::Presenter::DoubleBuffer);

    let _ = tty.inner.take_writes();
    let canvas = make_solid_canvas(560, 280, [180, 200, 240, 255]);
    kitty.draw(&mut tty, whole_frame(&canvas, false)).unwrap();
    let mut sim = LibGhosttyVtSim::new((14, 28));
    for flush in tty.inner.take_writes() {
        sim.feed_flush(&flush, None);
    }
    assert_eq!(sim.render_canvas(560, 280), canvas.pixels);
}

#[test]
fn detached_ack_reprobes_with_wan_timeout_so_late_ssh_client_recovers() {
    struct LateAttachTty {
        inner: CaptureTty,
        seen_timeouts: Vec<u64>,
        respond_on_full_timeout_after: usize,
        calls: usize,
    }
    impl Tty for LateAttachTty {
        fn output(&self) -> io::Result<Output> {
            self.inner.output()
        }
        fn read_reply(
            &mut self,
            timeout_ms: u64,
            find: &mut dyn FnMut(&[u8]) -> Option<std::ops::Range<usize>>,
        ) -> io::Result<bool> {
            self.seen_timeouts.push(timeout_ms);
            self.calls += 1;
            if self.calls >= self.respond_on_full_timeout_after && timeout_ms >= ACK_TIMEOUT_MS {
                let reply = format!("\x1b_Gi={ACK_ID_BASE};OK\x1b\\");
                return Ok(find(reply.as_bytes()).is_some());
            }
            Ok(false)
        }
        fn host_send(&mut self, message: serde_json::Value) -> io::Result<()> {
            self.inner.host_send(message)
        }
        fn host(&self) -> Option<Host> {
            self.inner.host()
        }
        fn wrapper(&self) -> Wrapper {
            self.inner.wrapper()
        }
        fn cell(&self) -> Option<(u32, u32)> {
            self.inner.cell()
        }
        fn screen(&self) -> Option<Screen> {
            self.inner.screen()
        }
    }

    let mut tty = LateAttachTty {
        inner: CaptureTty::new((14, 28)),
        seen_timeouts: Vec::new(),
        respond_on_full_timeout_after: 5,
        calls: 0,
    };
    let mut kitty = Kitty::new(
        &mut tty,
        &TestEnv(vec![("HC_TERMINAL_ID", "t168"), ("TERMINAL_BROWSER_FRAMES", "inline")]),
    )
    .unwrap();
    tty.seen_timeouts.clear();
    tty.calls = 0;

    // Simulate entering detached mode (ACK_DETACHED_THRESHOLD consecutive timeouts), then
    // advancing to the periodic full-timeout reprobe interval where a WAN SSH client responds.
    kitty.double_buffer.ack_consecutive_timeouts = ACK_DETACHED_THRESHOLD;
    for step in 0..(ACK_REPROBE_INTERVAL as usize) {
        kitty.double_buffer.ack_consecutive_timeouts = ACK_DETACHED_THRESHOLD + step as u8;
        kitty.wait_double_buffer_ack(&mut tty, ACK_ID_BASE).unwrap();
        if kitty.double_buffer.ack_consecutive_timeouts == 0 {
            break;
        }
    }
    assert_eq!(
        kitty.double_buffer.ack_consecutive_timeouts, 0,
        "periodic full-timeout reprobe must allow a late-attaching WAN SSH client to recover"
    );
    assert!(
        tty.seen_timeouts.contains(&ACK_DETACHED_TIMEOUT_MS),
        "expected short timeout while detached: {:?}",
        tty.seen_timeouts
    );
    assert!(
        tty.seen_timeouts.contains(&ACK_TIMEOUT_MS),
        "expected WAN-safe full timeout on reprobe: {:?}",
        tty.seen_timeouts
    );
}
