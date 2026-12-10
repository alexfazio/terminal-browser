use std::io;
use std::sync::Arc;
use std::time::Instant;

use pixel_core::surfaces::Rect;
use pixel_raster::{Canvas, PixelFrame as Frame};
use rayon::prelude::*;

use crate::{Kitty, Tty, Vars};

const TARGET_TILE_W: u32 = 256;
const TARGET_TILE_H: u32 = 128;

// Herdr.app's GPUI texture cache (`gpui::app::App::prune_image_assets`, 0x10178aa84) evicts
// LRU images past 128 live textures or 128 MiB uncompressed RGBA. Capping base tiles at <= 24
// (4x6) and overlays at <= 2 per slot keeps steady-state live images <= 72 and swap peaks <= 80,
// comfortably below 128 even with Herdr UI chrome icons.
const MAX_GRID_COLS: u32 = 4;
const MAX_GRID_ROWS: u32 = 6;

// Disjoint from full image_id, probe IDs (299..302), tiles (100_000..), and layers (1_000_000..2_000_000).
const FIRST_ID: u32 = 3_000_000;
const ID_SPAN: u32 = 990_000;
const ACK_ID_BASE: u32 = 3_999_000;
const ACK_ID_SPAN: u32 = 1_000;

// Keep every flushed batch and every un-acked window strictly below herdr-core's ~3–4 MB PTY
// broadcast ceiling so herdr-core never drops a=t, a=p, or a=d commands.
pub(super) const MAX_BURST_WIRE_BYTES: usize = 512_000;
const ACK_THRESHOLD_BYTES: usize = 512_000;
const MAX_BATCH_RAW_BYTES: usize = 16 * 1024 * 1024;
const MAX_BATCH_IMAGES: usize = 8;
const ACK_TIMEOUT_MS: u64 = 1000;
const ACK_DETACHED_TIMEOUT_MS: u64 = 150;
const ACK_DETACHED_THRESHOLD: u8 = 4;
const ACK_REPROBE_INTERVAL: u8 = 8;
const MAX_Z: i32 = 1_000_000_000;

pub(crate) fn is_herdr_terminal(env: &dyn Vars) -> bool {
    env.var("HC_TERMINAL_ID").is_some_and(|v| !v.is_empty())
        || env.var("HC_TERMINAL_SOCKET").is_some_and(|v| !v.is_empty())
        || env.var("__CFBundleIdentifier").as_deref() == Some("dev.herdr.app")
}

#[derive(Debug, Clone)]
struct Overlay {
    id: u32,
}

#[derive(Debug, Clone)]
struct Slot {
    rect: Rect,
    col1: u32,
    row1: u32,
    base_id: Option<u32>,
    base_cell_hashes: Vec<[u64; 2]>,
    base_rgba: Arc<Vec<u8>>,
    overlays: Vec<Overlay>,
    shown: Arc<Vec<u8>>,
}

#[derive(Debug, Default)]
pub(crate) struct DoubleBuffer {
    size: Option<(u32, u32)>,
    cell: Option<(u32, u32)>,
    slots: Vec<Slot>,
    next_id_offset: u32,
    next_ack_offset: u32,
    next_z: i32,
    unacked_bytes: usize,
    pending_ack: Option<u32>,
    ack_consecutive_timeouts: u8,
}

impl DoubleBuffer {
    fn alloc_id(&mut self) -> u32 {
        let id = FIRST_ID + self.next_id_offset;
        self.next_id_offset = (self.next_id_offset + 1) % ID_SPAN;
        id
    }

    fn alloc_ack_id(&mut self) -> u32 {
        let id = ACK_ID_BASE + self.next_ack_offset;
        self.next_ack_offset = (self.next_ack_offset + 1) % ACK_ID_SPAN;
        id
    }

    fn alloc_z(&mut self) -> i32 {
        self.next_z += 1;
        self.next_z
    }

    fn retire_all_live_ids(&mut self) -> Vec<u32> {
        let mut ids = Vec::new();
        for slot in &mut self.slots {
            if let Some(id) = slot.base_id.take() {
                ids.push(id);
            }
            for ov in slot.overlays.drain(..) {
                ids.push(ov.id);
            }
            slot.base_cell_hashes.clear();
            slot.base_rgba = Arc::new(Vec::new());
            slot.shown = Arc::new(Vec::new());
        }
        ids
    }

    fn build_slots(size: (u32, u32), cell: (u32, u32)) -> Vec<Slot> {
        let (w, h) = size;
        if w == 0 || h == 0 {
            return Vec::new();
        }
        let cw = cell.0.max(1);
        let ch = cell.1.max(1);
        let min_tile_w = w.div_ceil(MAX_GRID_COLS).max(TARGET_TILE_W);
        let min_tile_h = h.div_ceil(MAX_GRID_ROWS).max(TARGET_TILE_H);
        let tile_cols = min_tile_w.div_ceil(cw).max(1);
        let tile_rows = min_tile_h.div_ceil(ch).max(1);
        let tile_w = tile_cols.saturating_mul(cw).max(1);
        let tile_h = tile_rows.saturating_mul(ch).max(1);

        let mut slots = Vec::with_capacity((MAX_GRID_COLS * MAX_GRID_ROWS) as usize);
        let mut gy = 0u32;
        let mut y = 0u32;
        while y < h {
            let sh = tile_h.min(h - y);
            let mut gx = 0u32;
            let mut x = 0u32;
            while x < w {
                let sw = tile_w.min(w - x);
                slots.push(Slot {
                    rect: Rect { x, y, w: sw, h: sh },
                    col1: 1 + gx * tile_cols,
                    row1: 1 + gy * tile_rows,
                    base_id: None,
                    base_cell_hashes: Vec::new(),
                    base_rgba: Arc::new(Vec::new()),
                    overlays: Vec::new(),
                    shown: Arc::new(Vec::new()),
                });
                x += tile_w;
                gx += 1;
            }
            y += tile_h;
            gy += 1;
        }
        slots
    }
}

struct EncodedUpload {
    id: u32,
    col1: u32,
    row1: u32,
    cell_span: Option<(u32, u32)>,
    raw_bytes: usize,
    transmit_bytes: Vec<u8>,
}

enum SlotUpdate {
    Clear,
    ReplaceBase { base_id: u32, base_hashes: Vec<[u64; 2]> },
    ReplaceOverlays { overlays: Vec<Overlay> },
}

struct EncodedSlot {
    slot_index: usize,
    rgba: Arc<Vec<u8>>,
    uploads: Vec<EncodedUpload>,
    deletes: Vec<u32>,
    update: SlotUpdate,
    dirty_pixels: u64,
}

fn hash_cell(rgba: &[u8], slot_w: u32, x0: u32, y0: u32, w: u32, h: u32) -> [u64; 2] {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325 ^ ((u64::from(w) << 32) | u64::from(h));
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4 ^ (u64::from(x0) << 16 | u64::from(y0));
    let stride = slot_w as usize * 4;
    let row_bytes = w as usize * 4;
    for y in y0..y0 + h {
        let row = &rgba[y as usize * stride + x0 as usize * 4..y as usize * stride + x0 as usize * 4 + row_bytes];
        let mut chunks = row.chunks_exact(8);
        for chunk in chunks.by_ref() {
            let word = u64::from_le_bytes(chunk.try_into().unwrap());
            h1 = (h1 ^ word).wrapping_mul(0x1000_0000_01b3);
            h2 = h2.wrapping_add(word.rotate_left(17)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut tail = [0u8; 8];
            tail[..rem.len()].copy_from_slice(rem);
            let word = u64::from_le_bytes(tail);
            h1 = (h1 ^ word).wrapping_mul(0x1000_0000_01b3);
            h2 = h2.wrapping_add(word.rotate_left(29)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }
    [h1, h2]
}

fn compute_cell_hashes(rgba: &[u8], rect: Rect, cell: (u32, u32)) -> Vec<[u64; 2]> {
    let (cw, ch) = (cell.0.max(1), cell.1.max(1));
    let cols = rect.w.div_ceil(cw);
    let rows = rect.h.div_ceil(ch);
    let mut hashes = Vec::with_capacity((cols * rows) as usize);
    for gy in 0..rows {
        let y0 = gy * ch;
        let bh = ch.min(rect.h - y0);
        for gx in 0..cols {
            let x0 = gx * cw;
            let bw = cw.min(rect.w - x0);
            hashes.push(hash_cell(rgba, rect.w, x0, y0, bw, bh));
        }
    }
    hashes
}

#[derive(Clone, Copy)]
struct CellBox {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl CellBox {
    fn area(self) -> u64 {
        u64::from(self.x1 - self.x0) * u64::from(self.y1 - self.y0)
    }

    fn to_canvas_rect(self, slot_rect: Rect, cell: (u32, u32)) -> Rect {
        let (cw, ch) = (cell.0.max(1), cell.1.max(1));
        let rx = slot_rect.x + self.x0 * cw;
        let ry = slot_rect.y + self.y0 * ch;
        let max_x = slot_rect.x + slot_rect.w;
        let max_y = slot_rect.y + slot_rect.h;
        let rx1 = (slot_rect.x + self.x1 * cw).min(max_x);
        let ry1 = (slot_rect.y + self.y1 * ch).min(max_y);
        Rect { x: rx, y: ry, w: rx1 - rx, h: ry1 - ry }
    }
}

fn mask_bbox(mask: &[bool], cols: u32, x_lo: u32, x_hi: u32, y_lo: u32, y_hi: u32) -> Option<CellBox> {
    let (mut min_x, mut min_y) = (u32::MAX, u32::MAX);
    let (mut max_x, mut max_y) = (0u32, 0u32);
    for y in y_lo..y_hi {
        let row_off = (y * cols) as usize;
        for x in x_lo..x_hi {
            if mask[row_off + x as usize] {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x + 1);
                max_y = max_y.max(y + 1);
            }
        }
    }
    if min_x == u32::MAX {
        None
    } else {
        Some(CellBox { x0: min_x, y0: min_y, x1: max_x, y1: max_y })
    }
}

fn best_two_split(mask: &[bool], cols: u32, bounds: CellBox) -> Option<(CellBox, CellBox, u64)> {
    let mut best: Option<(CellBox, CellBox, u64)> = None;
    for cut_y in bounds.y0 + 1..bounds.y1 {
        if let (Some(a), Some(b)) = (
            mask_bbox(mask, cols, bounds.x0, bounds.x1, bounds.y0, cut_y),
            mask_bbox(mask, cols, bounds.x0, bounds.x1, cut_y, bounds.y1),
        ) {
            let area = a.area() + b.area();
            if best.is_none_or(|(_, _, prev)| area < prev) {
                best = Some((a, b, area));
            }
        }
    }
    for cut_x in bounds.x0 + 1..bounds.x1 {
        if let (Some(a), Some(b)) = (
            mask_bbox(mask, cols, bounds.x0, cut_x, bounds.y0, bounds.y1),
            mask_bbox(mask, cols, cut_x, bounds.x1, bounds.y0, bounds.y1),
        ) {
            let area = a.area() + b.area();
            if best.is_none_or(|(_, _, prev)| area < prev) {
                best = Some((a, b, area));
            }
        }
    }
    best
}

/// Partition all dirty cells into 1 to 3 disjoint cell-aligned boxes, minimizing covered area.
/// Turns L-shaped border glows into 2 tiny strips and 3-sided U-shapes (e.g. corner glow +
/// dropdown shadow) into 3 tiny strips instead of promoting a noisy corner tile to ReplaceBase.
fn decompose_dirty_cells(mask: &[bool], cols: u32, rows: u32) -> Vec<CellBox> {
    let Some(single) = mask_bbox(mask, cols, 0, cols, 0, rows) else {
        return Vec::new();
    };
    let single_area = single.area();
    let best_pair = best_two_split(mask, cols, single);

    // Check 3-box U-shape decomposition: split once horizontally or vertically along the top/bottom/left/right
    // boundary and then split the larger half into two disjoint boxes.
    let mut best_triple: Option<(CellBox, CellBox, CellBox, u64)> = None;
    let try_split_second = |first: CellBox, second: CellBox, out: &mut Option<(CellBox, CellBox, CellBox, u64)>| {
        if let Some((b1, b2, sub_area)) = best_two_split(mask, cols, second) {
            let total = first.area() + sub_area;
            if out.is_none_or(|(_, _, _, prev)| total < prev) {
                *out = Some((first, b1, b2, total));
            }
        }
    };
    if let Some((a, b, _)) = best_pair {
        try_split_second(a, b, &mut best_triple);
        try_split_second(b, a, &mut best_triple);
    }
    // Also check a shallow strip cut on each side of `single` so U-shapes whose first 2-split didn't
    // save area on its own still decompose cleanly into 3 thin strips.
    for cut_y in single.y0 + 1..single.y1 {
        if let (Some(a), Some(b)) = (
            mask_bbox(mask, cols, single.x0, single.x1, single.y0, cut_y),
            mask_bbox(mask, cols, single.x0, single.x1, cut_y, single.y1),
        ) {
            if a.area() < b.area() {
                try_split_second(a, b, &mut best_triple);
            } else {
                try_split_second(b, a, &mut best_triple);
            }
        }
    }

    let best_two_area = best_pair.map_or(single_area, |(_, _, a)| a);
    if let Some((a, b, c, triple_area)) = best_triple
        && triple_area * 100 <= best_two_area * 65
        && triple_area * 100 <= single_area * 55
    {
        return vec![a, b, c];
    }
    if let Some((a, b, pair_area)) = best_pair
        && pair_area * 100 <= single_area * 65
    {
        return vec![a, b];
    }
    vec![single]
}

/// Build an overlay RGBA buffer for `sub` that composites bit-identically over `base_rgba`
/// under Porter-Duff SrcOver, or return `None` if any changed pixel cannot be represented
/// without ghosting (causing the caller to promote the slot to a clean `ReplaceBase`).
///
/// Unchanged pixels (`cur == base`, including static semi-transparent `a=64` window borders)
/// are masked to `[0, 0, 0, 0]` so SrcOver reproduces `base` without double-blending and
/// unchanged padding inside cell-aligned boxes compresses to nearly zero wire bytes.
fn build_exact_overlay_over_base(
    slot_rgba: &[u8],
    base_rgba: &[u8],
    slot_rect: Rect,
    sub: Rect,
) -> Option<Vec<u8>> {
    if base_rgba.len() != slot_rgba.len() {
        return None;
    }
    let ox = (sub.x - slot_rect.x) as usize;
    let oy = (sub.y - slot_rect.y) as usize;
    let slot_w = slot_rect.w as usize;
    let sub_w = sub.w as usize;
    let mut out = vec![0u8; sub.area() as usize * 4];
    for row in 0..sub.h as usize {
        let base_row = (oy + row) * slot_w + ox;
        let sub_row = row * sub_w;
        for col in 0..sub_w {
            let soff = (base_row + col) * 4;
            let cur = &slot_rgba[soff..soff + 4];
            let base = &base_rgba[soff..soff + 4];
            if cur == base {
                continue;
            }
            if cur[3] == 255 || base[3] == 0 {
                let doff = (sub_row + col) * 4;
                out[doff..doff + 4].copy_from_slice(cur);
                continue;
            }
            return None;
        }
    }
    Some(out)
}

fn cell_span_for(rect: Rect, cw: u32, ch: u32) -> Option<(u32, u32)> {
    (rect.w > 0 && rect.h > 0 && rect.w % cw == 0 && rect.h % ch == 0)
        .then_some((rect.w / cw, rect.h / ch))
}

fn encode_slot(
    slot_index: usize,
    slot: &Slot,
    ids: [u32; 3],
    canvas: &Canvas,
    cell: (u32, u32),
    premultiplied: bool,
    wrapper: crate::Wrapper,
) -> Option<EncodedSlot> {
    let rect = slot.rect;
    let rgba = super::copy_rect(canvas, rect, premultiplied);
    if slot.base_id.is_some() && *slot.shown == rgba {
        return None;
    }

    let mut old_overlay_ids: Vec<u32> = slot.overlays.iter().map(|ov| ov.id).collect();
    if super::transparent(canvas, rect) {
        if slot.base_id.is_none() && old_overlay_ids.is_empty() && *slot.shown == rgba {
            return None;
        }
        let mut deletes = Vec::with_capacity(old_overlay_ids.len() + 1);
        if let Some(base) = slot.base_id {
            deletes.push(base);
        }
        deletes.append(&mut old_overlay_ids);
        return Some(EncodedSlot {
            slot_index,
            rgba: Arc::new(rgba),
            uploads: Vec::new(),
            deletes,
            update: SlotUpdate::Clear,
            dirty_pixels: 0,
        });
    }

    let cur_hashes = compute_cell_hashes(&rgba, rect, cell);
    let (cw, ch) = (cell.0.max(1), cell.1.max(1));

    // When a live base tile exists, diff against the base tile's cell hashes.
    // - If 0 cells differ from base (e.g., dropdown/hover closed), delete overlays only (0 KB upload!).
    // - If < 55% of the slot differs from base, upload only 1–2 tight cell-aligned overlays on top.
    // - Otherwise replace the base tile cleanly (deleting old base + old overlays).
    if let Some(old_base) = slot.base_id
        && slot.base_cell_hashes.len() == cur_hashes.len()
    {
        let cols = rect.w.div_ceil(cw);
        let rows = rect.h.div_ceil(ch);
        let diff_mask: Vec<bool> = cur_hashes
            .iter()
            .zip(slot.base_cell_hashes.iter())
            .map(|(a, b)| a != b)
            .collect();
        let boxes = decompose_dirty_cells(&diff_mask, cols, rows);
        if boxes.is_empty() {
            if old_overlay_ids.is_empty() {
                return None;
            }
            return Some(EncodedSlot {
                slot_index,
                rgba: Arc::new(rgba),
                uploads: Vec::new(),
                deletes: old_overlay_ids,
                update: SlotUpdate::ReplaceOverlays { overlays: Vec::new() },
                dirty_pixels: 0,
            });
        }
        let rects: Vec<Rect> = boxes.into_iter().map(|b| b.to_canvas_rect(rect, cell)).collect();
        let covered_px: u64 = rects.iter().map(|r| r.area()).sum();
        if covered_px * 100 < rect.area() * 55 {
            let sub_buffers: Option<Vec<(Rect, Vec<u8>)>> = rects
                .into_iter()
                .map(|sub| {
                    build_exact_overlay_over_base(&rgba, &slot.base_rgba, rect, sub)
                        .map(|buf| (sub, buf))
                })
                .collect();
            if let Some(sub_buffers) = sub_buffers {
                let mut uploads = Vec::with_capacity(sub_buffers.len());
                let mut overlays = Vec::with_capacity(sub_buffers.len());
                for (idx, (sub, sub_rgba)) in sub_buffers.into_iter().enumerate() {
                    let id = ids[idx];
                    let transmit_bytes =
                        crate::kitty::kitty_transmit_unplaced_inline(id, sub.w, sub.h, &sub_rgba, wrapper);
                    uploads.push(EncodedUpload {
                        id,
                        col1: 1 + sub.x / cw,
                        row1: 1 + sub.y / ch,
                        cell_span: cell_span_for(sub, cw, ch),
                        raw_bytes: sub_rgba.len(),
                        transmit_bytes,
                    });
                    overlays.push(Overlay { id });
                }
                return Some(EncodedSlot {
                    slot_index,
                    rgba: Arc::new(rgba),
                    uploads,
                    deletes: old_overlay_ids,
                    update: SlotUpdate::ReplaceOverlays { overlays },
                    dirty_pixels: covered_px,
                });
            }
        }

        // Promote to full base replacement (deletes old base AND any old overlays after new base is placed).
        let base_id = ids[0];
        let transmit_bytes =
            crate::kitty::kitty_transmit_unplaced_inline(base_id, rect.w, rect.h, &rgba, wrapper);
        let mut deletes = Vec::with_capacity(old_overlay_ids.len() + 1);
        deletes.push(old_base);
        deletes.append(&mut old_overlay_ids);
        return Some(EncodedSlot {
            slot_index,
            rgba: Arc::new(rgba),
            uploads: vec![EncodedUpload {
                id: base_id,
                col1: slot.col1,
                row1: slot.row1,
                cell_span: cell_span_for(rect, cw, ch),
                raw_bytes: rect.area() as usize * 4,
                transmit_bytes,
            }],
            deletes,
            update: SlotUpdate::ReplaceBase { base_id, base_hashes: cur_hashes },
            dirty_pixels: rect.area(),
        });
    }

    // Initial base tile upload (no prior base exists).
    let base_id = ids[0];
    let transmit_bytes = crate::kitty::kitty_transmit_unplaced_inline(base_id, rect.w, rect.h, &rgba, wrapper);
    Some(EncodedSlot {
        slot_index,
        rgba: Arc::new(rgba),
        uploads: vec![EncodedUpload {
            id: base_id,
            col1: slot.col1,
            row1: slot.row1,
            cell_span: cell_span_for(rect, cw, ch),
            raw_bytes: rect.area() as usize * 4,
            transmit_bytes,
        }],
        deletes: old_overlay_ids,
        update: SlotUpdate::ReplaceBase { base_id, base_hashes: cur_hashes },
        dirty_pixels: rect.area(),
    })
}

fn kitty_ack_query(ack_id: u32, wrapper: crate::Wrapper) -> Vec<u8> {
    let raw = format!("\x1b_Ga=q,f=32,s=1,v=1,t=d,i={ack_id};AAAAAA==\x1b\\");
    wrapper.wrap(raw.as_bytes())
}

fn find_ack_reply(buf: &[u8], ack_id: u32) -> Option<std::ops::Range<usize>> {
    let needle = format!("\x1b_Gi={ack_id};");
    let start = buf.windows(needle.len()).position(|w| w == needle.as_bytes())?;
    let tail = &buf[start + needle.len()..];
    let end = start + needle.len() + tail.windows(2).position(|w| w == b"\x1b\\")? + 2;
    Some(start..end)
}

/// Place an already-transmitted tile/overlay. Emitting explicit `c,r` cell spans keeps tiles
/// seamlessly abutting across multi-DPI Herdr attachments (e.g. a 9x18 MacBook Pro cell grid
/// viewed concurrently on a 14x28 5K display) while staying 1:1 pixel-exact when DPIs match.
fn kitty_place_double_buffer(
    image_id: u32,
    cell_span: Option<(u32, u32)>,
    z: i32,
    wrapper: crate::Wrapper,
) -> Vec<u8> {
    let mut keys = format!("a=p,i={image_id},p={},C=1", crate::kitty::PLACEMENT_ID);
    if let Some((cols, rows)) = cell_span {
        keys.push_str(&format!(",c={cols},r={rows}"));
    }
    if z != 0 {
        keys.push_str(&format!(",z={z}"));
    }
    let seq = format!("\x1b_G{keys},q=2\x1b\\");
    wrapper.wrap(seq.as_bytes())
}

fn emit_batch(
    batch: &[&EncodedSlot],
    extra_retire: &[u32],
    z: i32,
    wrapper: crate::Wrapper,
    dst: &mut Vec<u8>,
) {
    // 1. Transmit every replacement tile/overlay offscreen (a=t, fresh ID) while existing tiles stay visible.
    for slot in batch {
        for up in &slot.uploads {
            dst.extend_from_slice(&up.transmit_bytes);
        }
    }
    // 2. Place every new tile/overlay strictly on top of older tiles (z > old_z).
    for slot in batch {
        for up in &slot.uploads {
            dst.extend_from_slice(format!("\x1b[{};{}H", up.row1, up.col1).as_bytes());
            dst.extend_from_slice(&kitty_place_double_buffer(up.id, up.cell_span, z, wrapper));
        }
    }
    // 3. Delete replaced and retired old IDs ONLY after every replacement is already visible.
    for slot in batch {
        for &old_id in &slot.deletes {
            dst.extend_from_slice(&crate::kitty::kitty_delete_one(old_id));
        }
    }
    for &old_id in extra_retire {
        dst.extend_from_slice(&crate::kitty::kitty_delete_one(old_id));
    }
}

impl Kitty {
    fn wait_double_buffer_ack(&mut self, tty: &mut dyn Tty, ack_id: u32) -> io::Result<()> {
        // Use the full WAN-safe timeout while attached, and periodically re-probe with the full
        // timeout even after entering detached mode so a high-RTT SSH client that attaches late
        // never livelocks below its RTT and overflows herdr-core's PTY broadcast buffer.
        let reprobe = self.double_buffer.ack_consecutive_timeouts >= ACK_DETACHED_THRESHOLD
            && self.double_buffer.ack_consecutive_timeouts % ACK_REPROBE_INTERVAL == 0;
        let timeout_ms = if self.double_buffer.ack_consecutive_timeouts >= ACK_DETACHED_THRESHOLD && !reprobe {
            ACK_DETACHED_TIMEOUT_MS
        } else {
            ACK_TIMEOUT_MS
        };
        let started = Instant::now();
        let matched = tty.read_reply(timeout_ms, &mut |buf| find_ack_reply(buf, ack_id))?;
        if matched {
            self.double_buffer.ack_consecutive_timeouts = 0;
        } else if started.elapsed().as_millis() >= 15 {
            self.double_buffer.ack_consecutive_timeouts =
                self.double_buffer.ack_consecutive_timeouts.saturating_add(1);
        }
        Ok(())
    }

    pub(crate) fn draw_double_buffer(
        &mut self,
        tty: &mut dyn Tty,
        frame: Frame<'_>,
        out: &mut Vec<u8>,
    ) -> io::Result<usize> {
        // Drain any pipelined ACK barrier from the previous frame before putting new bytes on the wire.
        if let Some(ack_id) = self.double_buffer.pending_ack.take() {
            self.wait_double_buffer_ack(tty, ack_id)?;
            self.double_buffer.unacked_bytes = 0;
        }

        let canvas = frame.canvas;
        let size = (canvas.width, canvas.height);
        let cell = self.cell();
        let wrapper = self.wrapper;

        let z_wrap = self.double_buffer.next_z >= MAX_Z;
        let layout_changed =
            z_wrap || self.double_buffer.size != Some(size) || self.double_buffer.cell != Some(cell);
        let mut retired_ids: Vec<u32> = Vec::new();
        if layout_changed {
            retired_ids = self.double_buffer.retire_all_live_ids();
            self.double_buffer.slots = DoubleBuffer::build_slots(size, cell);
            self.double_buffer.size = Some(size);
            self.double_buffer.cell = Some(cell);
            if z_wrap {
                self.double_buffer.next_z = 0;
            }
        }

        let slot_count = self.double_buffer.slots.len();
        let dirty_flags: Vec<bool> = self
            .double_buffer
            .slots
            .iter()
            .map(|slot| {
                if slot.base_id.is_some() && !frame.premultiplied {
                    !rect_matches_raw(canvas, slot.rect, &slot.shown)
                } else {
                    true
                }
            })
            .collect();
        let candidate_ids: Vec<Option<[u32; 3]>> = dirty_flags
            .into_iter()
            .map(|changed| {
                changed.then(|| [
                    self.double_buffer.alloc_id(),
                    self.double_buffer.alloc_id(),
                    self.double_buffer.alloc_id(),
                ])
            })
            .collect();

        let slots_ref = &self.double_buffer.slots;
        let encoded: Vec<EncodedSlot> = pixel_core::profiler::span("present.double_buffer_encode", || {
            (0..slot_count)
                .into_par_iter()
                .filter_map(|idx| {
                    let ids = candidate_ids[idx]?;
                    encode_slot(idx, &slots_ref[idx], ids, canvas, cell, frame.premultiplied, wrapper)
                })
                .collect()
        });

        if encoded.is_empty() && retired_ids.is_empty() {
            return Ok(0);
        }

        let z = self.double_buffer.alloc_z();

        let mut dirty_pixels = 0u64;
        for item in &encoded {
            let slot = &mut self.double_buffer.slots[item.slot_index];
            slot.shown = Arc::clone(&item.rgba);
            dirty_pixels += item.dirty_pixels;
            match &item.update {
                SlotUpdate::Clear => {
                    slot.base_id = None;
                    slot.base_cell_hashes.clear();
                    slot.base_rgba = Arc::new(Vec::new());
                    slot.overlays.clear();
                }
                SlotUpdate::ReplaceBase { base_id, base_hashes } => {
                    slot.base_id = Some(*base_id);
                    slot.base_cell_hashes = base_hashes.clone();
                    slot.base_rgba = Arc::clone(&item.rgba);
                    slot.overlays.clear();
                }
                SlotUpdate::ReplaceOverlays { overlays } => {
                    slot.overlays = overlays.clone();
                }
            }
        }

        // Partition encoded slots into burst-capped, RAM-capped, image-count-capped batches.
        let mut batches: Vec<Vec<&EncodedSlot>> = Vec::new();
        let mut cur: Vec<&EncodedSlot> = Vec::new();
        let mut cur_bytes = 0usize;
        let mut cur_raw = 0usize;
        let mut cur_imgs = 0usize;
        for item in &encoded {
            let est: usize = item.uploads.iter().map(|u| u.transmit_bytes.len() + 96).sum::<usize>()
                + item.deletes.len() * 32;
            let raw: usize = item.uploads.iter().map(|u| u.raw_bytes).sum();
            let imgs = item.uploads.len();
            if !cur.is_empty()
                && (cur_bytes + est > MAX_BURST_WIRE_BYTES
                    || cur_raw + raw > MAX_BATCH_RAW_BYTES
                    || cur_imgs + imgs > MAX_BATCH_IMAGES)
            {
                batches.push(std::mem::take(&mut cur));
                cur_bytes = 0;
                cur_raw = 0;
                cur_imgs = 0;
            }
            cur.push(item);
            cur_bytes += est;
            cur_raw += raw;
            cur_imgs += imgs;
        }
        if !cur.is_empty() || !retired_ids.is_empty() {
            batches.push(cur);
        }

        let last_idx = batches.len().saturating_sub(1);
        let mut total_written = 0usize;
        for (idx, batch) in batches.iter().enumerate() {
            let extra = if idx == last_idx { &retired_ids[..] } else { &[] };
            if idx < last_idx {
                let mut sub = Vec::new();
                emit_batch(batch, extra, z, wrapper, &mut sub);
                let ack_id = self.double_buffer.alloc_ack_id();
                sub.extend_from_slice(&kitty_ack_query(ack_id, wrapper));
                total_written += sub.len();
                self.write_synchronized(&sub)?;
                self.wait_double_buffer_ack(tty, ack_id)?;
                self.double_buffer.unacked_bytes = 0;
            } else {
                let before = out.len();
                emit_batch(batch, extra, z, wrapper, out);
                let written = out.len() - before;
                self.double_buffer.unacked_bytes += written;
                if self.double_buffer.unacked_bytes >= ACK_THRESHOLD_BYTES {
                    let ack_id = self.double_buffer.alloc_ack_id();
                    out.extend_from_slice(&kitty_ack_query(ack_id, wrapper));
                    self.double_buffer.pending_ack = Some(ack_id);
                }
                total_written += out.len() - before;
            }
        }

        pixel_core::profiler::count("present.pixels", || dirty_pixels);
        Ok(total_written)
    }
}

fn rect_matches_raw(canvas: &Canvas, rect: Rect, shown: &[u8]) -> bool {
    let expected_len = rect.area() as usize * 4;
    if shown.len() != expected_len {
        return false;
    }
    let stride = canvas.width as usize * 4;
    let row_len = rect.w as usize * 4;
    for (i, row) in (rect.y..rect.y + rect.h).enumerate() {
        let start = row as usize * stride + rect.x as usize * 4;
        if canvas.pixels[start..start + row_len] != shown[i * row_len..(i + 1) * row_len] {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests;
