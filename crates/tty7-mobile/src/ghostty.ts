import type { TerminalSnapshot } from "./proto/model";

type Field = { offset: number; size: number; type: string };
type NativeType = { size: number; fields: Record<string, Field>; values: Record<string, number> };
type Exports = Record<string, (...args: any[]) => any> & { memory: WebAssembly.Memory; __indirect_function_table: WebAssembly.Table };

let exports: Exports;
let types: Record<string, NativeType>;
let loading: Promise<void> | undefined;
const utf8 = new TextEncoder();
const text = new TextDecoder();
const view = () => new DataView(exports.memory.buffer);
const bytes = () => new Uint8Array(exports.memory.buffer);
const value = (type: string, key: string) => types[type].values[key];
const offset = (type: string, field: string) => types[type].fields[field].offset;
const check = (result: number) => { if (result !== 0) throw new Error(`Ghostty error ${result}`); };

function allocate(type: string) {
  const length = types[type].size;
  const ptr = exports.ghostty_wasm_alloc(length);
  if (!ptr) throw new Error("Ghostty allocation failed");
  bytes().fill(0, ptr, ptr + length);
  if (types[type].fields?.size) view().setUint32(ptr, length, true);
  return ptr;
}
function free(ptr: number, type: string) { exports.ghostty_wasm_free(ptr, types[type].size); }
function construct(fn: string, ...args: number[]) {
  const slot = exports.ghostty_wasm_alloc_opaque();
  try { check(exports[fn](0, slot, ...args)); return exports.ghostty_wasm_take_opaque(slot); }
  finally { exports.ghostty_wasm_free_opaque(slot); }
}
function callback(arity: number, result: boolean, fn: (...args: number[]) => number | void) {
  const signature = [1, 0x60, arity, ...Array(arity).fill(0x7f), result ? 1 : 0, ...(result ? [0x7f] : [])];
  const imported = [1, 1, 101, 1, 102, 0, 0];
  const exported = [1, 1, 102, 0, 0];
  const module = new WebAssembly.Module(new Uint8Array([0,97,115,109,1,0,0,0,1,signature.length,...signature,2,imported.length,...imported,7,exported.length,...exported]));
  const instance = new WebAssembly.Instance(module, { e: { f: fn } });
  const index = exports.__indirect_function_table.grow(1);
  exports.__indirect_function_table.set(index, instance.exports.f);
  return index;
}

export function init() {
  return loading ??= (async () => {
    const response = await fetch("/ghostty-vt.wasm");
    if (!response.ok) throw new Error(`Ghostty WASM download failed: ${response.status}`);
    const result = await WebAssembly.instantiate(await response.arrayBuffer(), {});
    exports = result.instance.exports as Exports;
    const ptr = exports.ghostty_type_json();
    let end = ptr; while (bytes()[end]) end++;
    types = JSON.parse(text.decode(bytes().subarray(ptr, end))).types;
  })();
}

export class Terminal {
  static readonly cellWidthEm = 0.6;
  static readonly cellHeightEm = 1.25;

  private terminal = 0;
  private render = 0;
  private rowsHandle = 0;
  private cells = 0;
  private decoder = 0;
  private searchHandle = 0;
  private readerIndex = 0;
  private source = new Uint8Array();
  private sourceOffset = 0;
  private frame = 0;
  private blinkTimer = 0;
  private cursorVisible = true;
  private canvas = document.createElement("canvas");
  private root = document.createElement("div");
  private scratch = 0;
  private renderHooks: (() => void)[] = [];
  private updateHooks: (() => void)[] = [];
  private scrollHooks: (() => void)[] = [];
  private imageCache = new Map<bigint, HTMLCanvasElement>();
  fontSize = 14;
  fontFamily = "monospace";
  onHistory?: (generation: string) => void;
  private generation = "0";
  private historyState: "ready" | "loading" | "done" = "ready";

  constructor(options: { fontSize: number; fontFamily: string }) {
    Object.assign(this, options);
    this.root.className = "ghostty-terminal";
    this.canvas.className = "ghostty-screen";
    this.root.append(this.canvas);
  }

  async open(element: HTMLElement) {
    await init();
    this.terminal = construct("ghostty_terminal_new", 80, 24);
    this.render = construct("ghostty_render_state_new");
    this.rowsHandle = construct("ghostty_render_state_row_iterator_new");
    this.cells = construct("ghostty_render_state_row_cells_new");
    this.scratch = exports.ghostty_wasm_alloc(4096);
    this.readerIndex = callback(4, true, (_userdata, buffer, capacity, read) => {
      const count = Math.min(capacity, this.source.length - this.sourceOffset);
      bytes().set(this.source.subarray(this.sourceOffset, this.sourceOffset + count), buffer);
      this.sourceOffset += count;
      view().setUint32(read, count, true);
      return 1;
    });
    element.append(this.root);
  }

  get cols() { return this.number("COLS", 2); }
  get rows() { return this.number("ROWS", 2); }
  get cursor() { return { x: this.number("CURSOR_X", 2), y: this.number("CURSOR_Y", 2), visible: !!this.number("CURSOR_VISIBLE", 1) }; }
  get alternate() { return this.number("ACTIVE_SCREEN", 4) === value("GhosttyTerminalScreen", "ALTERNATE"); }
  get mouseTracking() { return !!this.number("MOUSE_TRACKING", 1); }

  private number(key: string, size: number) {
    if (!this.terminal) return 0;
    check(exports.ghostty_terminal_get(this.terminal, value("GhosttyTerminalData", key), this.scratch));
    return size === 1 ? view().getUint8(this.scratch) : size === 2 ? view().getUint16(this.scratch, true) : view().getUint32(this.scratch, true);
  }
  mode(mode: number) {
    view().setUint16(this.scratch, mode, true);
    check(exports.ghostty_terminal_get(this.terminal, value("GhosttyTerminalData", "MODE"), this.scratch));
    return !!view().getUint8(this.scratch + offset("GhosttyTerminalModeConfig", "value"));
  }
  scrollbar() {
    if (!this.terminal) return { total: 0, offset: 0, len: 0 };
    check(exports.ghostty_terminal_get(this.terminal, value("GhosttyTerminalData", "SCROLLBAR"), this.scratch));
    return { total: Number(view().getBigUint64(this.scratch, true)), offset: Number(view().getBigUint64(this.scratch + 8, true)), len: Number(view().getBigUint64(this.scratch + 16, true)) };
  }
  write(data: Uint8Array) {
    const ptr = exports.ghostty_wasm_alloc(data.length);
    bytes().set(data, ptr);
    exports.ghostty_terminal_vt_write(this.terminal, ptr, data.length);
    exports.ghostty_wasm_free(ptr, data.length);
    this.changed();
  }
  restore(snapshot: TerminalSnapshot) {
    this.source = Uint8Array.from(atob(snapshot.data!), ch => ch.charCodeAt(0));
    this.sourceOffset = 0;
    const reader = allocate("GhosttyReader");
    view().setUint32(reader + offset("GhosttyReader", "read"), this.readerIndex, true);
    let decoder = 0, terminal = 0;
    try {
      decoder = construct("ghostty_snapshot_decoder_new", reader);
      check(exports.ghostty_snapshot_decoder_ready(decoder, this.scratch));
      terminal = view().getUint32(this.scratch, true);
      for (let i = 0; i < (snapshot.records ?? 0); i++) check(exports.ghostty_snapshot_decoder_next(decoder));
    } catch (error) {
      if (decoder) exports.ghostty_snapshot_decoder_free(decoder);
      if (terminal) exports.ghostty_terminal_free(terminal);
      throw error;
    } finally { free(reader, "GhosttyReader"); }
    if (this.decoder) exports.ghostty_snapshot_decoder_free(this.decoder);
    if (this.searchHandle) { exports.ghostty_search_free(this.searchHandle); this.searchHandle = 0; }
    if (this.terminal) exports.ghostty_terminal_free(this.terminal);
    this.decoder = decoder;
    this.terminal = terminal;
    this.imageCache.clear();
    this.generation = snapshot.generation!;
    this.historyState = "ready";
    this.changed();
  }
  history(part: TerminalSnapshot) {
    if (part.generation !== this.generation) return;
    const data = Uint8Array.from(atob(part.data ?? ""), ch => ch.charCodeAt(0));
    const remaining = this.source.subarray(this.sourceOffset);
    this.source = new Uint8Array(remaining.length + data.length);
    this.source.set(remaining); this.source.set(data, remaining.length); this.sourceOffset = 0;
    for (let i = 0; i < Math.max(1, part.records ?? 0); i++) {
      const result = exports.ghostty_snapshot_decoder_next(this.decoder);
      if (result === value("GhosttyResult", "NO_VALUE")) { this.historyState = "done"; break; }
      check(result);
    }
    if (this.historyState !== "done") this.historyState = "ready";
    this.changed();
  }
  resize(cols: number, rows: number, cellWidth = 8, cellHeight = 16) {
    check(exports.ghostty_terminal_resize(this.terminal, cols, rows, cellWidth, cellHeight)); this.changed();
  }
  scroll(delta: number) {
    const behavior = allocate("GhosttyTerminalScrollViewport");
    view().setUint32(behavior, value("GhosttyTerminalScrollViewportTag", "DELTA"), true);
    view().setInt32(behavior + offset("GhosttyTerminalScrollViewport", "value"), delta, true);
    check(exports.ghostty_terminal_scroll_viewport(this.terminal, behavior));
    free(behavior, "GhosttyTerminalScrollViewport");
    if (this.historyState === "ready" && this.scrollbar().offset === 0) { this.historyState = "loading"; this.onHistory?.(this.generation); }
    for (const hook of this.scrollHooks) hook();
    this.refresh();
  }
  scrollTo(row: number) { this.scroll(row - this.scrollbar().offset); }
  bottom() { const bar = this.scrollbar(); this.scroll(bar.total - bar.len - bar.offset); }
  onFrame(fn: () => void) { this.renderHooks.push(fn); }
  onUpdate(fn: () => void) { this.updateHooks.push(fn); }
  onViewport(fn: () => void) { this.scrollHooks.push(fn); }
  private changed() { this.cursorVisible = true; for (const hook of this.updateHooks) hook(); this.refresh(); }
  refresh() {
    // Keep the page background until restore() installs the first snapshot.
    if (!this.decoder || this.frame) return;
    this.frame = requestAnimationFrame(() => {
      this.frame = 0;
      this.paint();
      for (const hook of this.renderHooks) hook();
    });
  }

  private gridRef(x: number, y: number, tag: string, out: number) {
    const point = allocate("GhosttyPoint");
    view().setInt32(point, value("GhosttyPointTag", tag), true);
    const coord = point + offset("GhosttyPoint", "value");
    view().setUint16(coord, x, true); view().setUint32(coord + offset("GhosttyPointCoordinate", "y"), y, true);
    const result = exports.ghostty_terminal_grid_ref(this.terminal, point, out);
    free(point, "GhosttyPoint"); return result;
  }
  line(y: number, trim = true) {
    const selection = allocate("GhosttySelection");
    const formatter = construct("ghostty_formatter_terminal_new", this.terminal);
    try {
      if (this.gridRef(0, y, "SCREEN", selection + offset("GhosttySelection", "start")) !== 0 || this.gridRef(this.cols - 1, y, "SCREEN", selection + offset("GhosttySelection", "end")) !== 0) return "";
      check(exports.ghostty_formatter_set(formatter, value("GhosttyFormatterOption", "SELECTION"), selection));
      view().setUint8(this.scratch, trim ? 1 : 0);
      check(exports.ghostty_formatter_set(formatter, value("GhosttyFormatterOption", "TRIM"), this.scratch));
      check(exports.ghostty_formatter_format_alloc(formatter, 0, this.scratch, this.scratch + 4));
      const ptr = view().getUint32(this.scratch, true), len = view().getUint32(this.scratch + 4, true);
      const result = text.decode(bytes().subarray(ptr, ptr + len));
      exports.ghostty_free(0, ptr, len); return result;
    } finally { exports.ghostty_formatter_free(formatter); free(selection, "GhosttySelection"); }
  }
  linePrefix(y: number, columns: number) {
    if (columns === 0) return "";
    const selection = allocate("GhosttySelection"), formatter = construct("ghostty_formatter_terminal_new", this.terminal);
    try {
      check(this.gridRef(0, y, "SCREEN", selection + offset("GhosttySelection", "start")));
      check(this.gridRef(columns - 1, y, "SCREEN", selection + offset("GhosttySelection", "end")));
      check(exports.ghostty_formatter_set(formatter, value("GhosttyFormatterOption", "SELECTION"), selection));
      view().setUint8(this.scratch, 0);
      check(exports.ghostty_formatter_set(formatter, value("GhosttyFormatterOption", "TRIM"), this.scratch));
      check(exports.ghostty_formatter_format_alloc(formatter, 0, this.scratch, this.scratch + 4));
      const ptr = view().getUint32(this.scratch, true), len = view().getUint32(this.scratch + 4, true);
      const result = text.decode(bytes().subarray(ptr, ptr + len)); exports.ghostty_free(0, ptr, len); return result;
    } finally { exports.ghostty_formatter_free(formatter); free(selection, "GhosttySelection"); }
  }
  wrapped(y: number) {
    if (this.gridRef(0, y, "SCREEN", this.scratch) !== 0) return false;
    check(exports.ghostty_grid_ref_row(this.scratch, this.scratch + 16));
    const row = view().getBigUint64(this.scratch + 16, true);
    check(exports.ghostty_row_get(row, value("GhosttyRowData", "WRAP_CONTINUATION"), this.scratch));
    return !!view().getUint8(this.scratch);
  }
  find(needle: string, older = true) {
    this.searchHandle ||= construct("ghostty_search_new", this.terminal);
    const data = utf8.encode(needle), ptr = exports.ghostty_wasm_alloc(Math.max(1, data.length));
    bytes().set(data, ptr); view().setUint32(this.scratch, ptr, true); view().setUint32(this.scratch + 4, data.length, true);
    check(exports.ghostty_search_set(this.searchHandle, value("GhosttySearchOption", "NEEDLE"), this.scratch));
    exports.ghostty_wasm_free(ptr, Math.max(1, data.length));
    check(exports.ghostty_search_run(this.searchHandle));
    const result = exports[older ? "ghostty_search_select_next" : "ghostty_search_select_prev"](this.searchHandle);
    if (result !== value("GhosttyResult", "NO_VALUE")) check(result);
    check(exports.ghostty_search_get(this.searchHandle, value("GhosttySearchData", "TOTAL_MATCHES"), this.scratch));
    const count = view().getUint32(this.scratch, true);
    const selected = exports.ghostty_search_get(this.searchHandle, value("GhosttySearchData", "SELECTED_INDEX"), this.scratch);
    const index = selected === 0 ? view().getUint32(this.scratch, true) : -1;
    this.refresh(); return { count, index };
  }
  clearSelection() { check(exports.ghostty_terminal_set(this.terminal, value("GhosttyTerminalOption", "SELECTION"), 0)); this.refresh(); }
  hasSelection() { return exports.ghostty_terminal_get(this.terminal, value("GhosttyTerminalData", "SELECTION"), this.scratch) === 0; }

  key(key: string, chars: string | undefined, mods: { shift?: boolean; alt?: boolean; control?: boolean; platform?: boolean } = {}) {
    const names: Record<string, string> = { up: "ARROW_UP", down: "ARROW_DOWN", left: "ARROW_LEFT", right: "ARROW_RIGHT", pageup: "PAGE_UP", pagedown: "PAGE_DOWN" };
    const name = names[key] ?? (/^\d$/.test(key) ? `DIGIT_${key}` : key.toUpperCase());
    const event = construct("ghostty_key_event_new"), encoder = construct("ghostty_key_encoder_new");
    const input = utf8.encode(chars ?? ""), ptr = exports.ghostty_wasm_alloc(Math.max(1, input.length));
    try {
      check(exports.ghostty_key_event_set_action(event, value("GhosttyKeyAction", "PRESS")));
      check(exports.ghostty_key_event_set_key(event, types.GhosttyKey.values[name] ?? value("GhosttyKey", "UNIDENTIFIED")));
      check(exports.ghostty_key_event_set_mods(event, (mods.shift ? 1 : 0) | (mods.control ? 2 : 0) | (mods.alt ? 4 : 0) | (mods.platform ? 8 : 0)));
      bytes().set(input, ptr); view().setUint32(this.scratch, ptr, true); view().setUint32(this.scratch + 4, input.length, true);
      check(exports.ghostty_key_event_set_utf8(event, this.scratch));
      check(exports.ghostty_key_encoder_set_from_terminal(encoder, this.terminal));
      check(exports.ghostty_key_encoder_encode(encoder, event, this.scratch + 16, 4000, this.scratch));
      return bytes().slice(this.scratch + 16, this.scratch + 16 + view().getUint32(this.scratch, true));
    } finally { exports.ghostty_key_event_free(event); exports.ghostty_key_encoder_free(encoder); exports.ghostty_wasm_free(ptr, Math.max(1, input.length)); }
  }
  paste(input: string) {
    const data = utf8.encode(input), ptr = exports.ghostty_wasm_alloc(Math.max(1, data.length)), out = exports.ghostty_wasm_alloc(data.length + 32);
    try { bytes().set(data, ptr); check(exports.ghostty_paste_encode(ptr, data.length, this.mode(2004), out, data.length + 32, this.scratch)); return bytes().slice(out, out + view().getUint32(this.scratch, true)); }
    finally { exports.ghostty_wasm_free(ptr, Math.max(1, data.length)); exports.ghostty_wasm_free(out, data.length + 32); }
  }

  mouse(button: "LEFT" | "RIGHT" | "FOUR" | "FIVE", x: number, y: number) {
    const event = construct("ghostty_mouse_event_new"), encoder = construct("ghostty_mouse_encoder_new");
    const size = allocate("GhosttyMouseEncoderSize"), position = allocate("GhosttyMousePosition");
    try {
      check(exports.ghostty_mouse_encoder_set_from_terminal(encoder, this.terminal));
      view().setUint32(size + offset("GhosttyMouseEncoderSize", "screen_width"), this.cols, true);
      view().setUint32(size + offset("GhosttyMouseEncoderSize", "screen_height"), this.rows, true);
      view().setUint32(size + offset("GhosttyMouseEncoderSize", "cell_width"), 1, true);
      view().setUint32(size + offset("GhosttyMouseEncoderSize", "cell_height"), 1, true);
      check(exports.ghostty_mouse_encoder_set(encoder, value("GhosttyMouseEncoderOption", "SIZE"), size));
      check(exports.ghostty_mouse_event_set_button(event, value("GhosttyMouseButton", button)));
      view().setFloat32(position, x + 0.5, true); view().setFloat32(position + 4, y + 0.5, true);
      check(exports.ghostty_mouse_event_set_position(event, position));
      const actions = button === "LEFT" || button === "RIGHT" ? ["PRESS", "RELEASE"] : ["PRESS"];
      let length = 0;
      for (const action of actions) {
        check(exports.ghostty_mouse_event_set_action(event, value("GhosttyMouseAction", action)));
        check(exports.ghostty_mouse_encoder_encode(encoder, event, this.scratch + 16 + length, 4000 - length, this.scratch));
        length += view().getUint32(this.scratch, true);
      }
      return bytes().slice(this.scratch + 16, this.scratch + 16 + length);
    } finally { exports.ghostty_mouse_encoder_free(encoder); exports.ghostty_mouse_event_free(event); free(size, "GhosttyMouseEncoderSize"); free(position, "GhosttyMousePosition"); }
  }

  private paintImages(ctx: CanvasRenderingContext2D, cell: number, height: number, layer: string, used: Set<bigint>) {
    const iter = construct("ghostty_render_state_image_iterator_new");
    view().setUint32(this.scratch, iter, true);
    check(exports.ghostty_render_state_get(this.render, value("GhosttyRenderStateData", "IMAGE_ITERATOR"), this.scratch));
    const graphics = this.number("KITTY_GRAPHICS", 4);
    const get = (key: string) => { check(exports.ghostty_render_state_image_get(iter, value("GhosttyRenderStateImageData", key), this.scratch)); return view().getInt32(this.scratch, true); };
    try {
      while (exports.ghostty_render_state_image_iterator_next(iter)) {
        if (get("LAYER") !== value("GhosttyImageLayer", layer)) continue;
        const id = get("IMAGE_ID"), x = get("VIEWPORT_COL"), y = get("VIEWPORT_ROW");
        const w = get("PIXEL_WIDTH"), h = get("PIXEL_HEIGHT"), ox = get("CELL_OFFSET_X"), oy = get("CELL_OFFSET_Y");
        const sx = get("SOURCE_X"), sy = get("SOURCE_Y"), sw = get("SOURCE_WIDTH"), sh = get("SOURCE_HEIGHT");
        check(exports.ghostty_render_state_image_get(iter, value("GhosttyRenderStateImageData", "IMAGE_GENERATION"), this.scratch));
        const generation = view().getBigUint64(this.scratch, true);
        let canvas = this.imageCache.get(generation);
        if (!canvas) {
          const image = exports.ghostty_kitty_graphics_image(graphics, id);
          const prop = (key: string) => { check(exports.ghostty_kitty_graphics_image_get(image, value("GhosttyKittyGraphicsImageData", key), this.scratch)); return view().getUint32(this.scratch, true); };
          const width = prop("WIDTH"), imageHeight = prop("HEIGHT"), format = prop("FORMAT");
          const result = exports.ghostty_kitty_graphics_image_get(image, value("GhosttyKittyGraphicsImageData", "PIXELS"), this.scratch);
          if (result === value("GhosttyResult", "NO_VALUE")) continue;
          check(result);
          const ptr = view().getUint32(this.scratch, true), len = view().getUint32(this.scratch + 4, true);
          const data = new Uint8ClampedArray(width * imageHeight * 4), source = bytes().subarray(ptr, ptr + len);
          if (format === value("GhosttyKittyImageFormat", "RGB")) {
            for (let p = 0, q = 0; p < source.length; p += 3, q += 4) { data[q] = source[p]; data[q + 1] = source[p + 1]; data[q + 2] = source[p + 2]; data[q + 3] = 255; }
          } else if (format === value("GhosttyKittyImageFormat", "GRAY") || format === value("GhosttyKittyImageFormat", "GRAY_ALPHA")) {
            const stride = format === value("GhosttyKittyImageFormat", "GRAY") ? 1 : 2;
            for (let p = 0, q = 0; p < source.length; p += stride, q += 4) { data[q] = data[q + 1] = data[q + 2] = source[p]; data[q + 3] = stride === 2 ? source[p + 1] : 255; }
          } else data.set(source);
          canvas = document.createElement("canvas"); canvas.width = width; canvas.height = imageHeight;
          canvas.getContext("2d")!.putImageData(new ImageData(data, width, imageHeight), 0, 0);
          this.imageCache.set(generation, canvas);
        }
        used.add(generation);
        const pw = this.number("WIDTH_PX", 4) / this.cols, ph = this.number("HEIGHT_PX", 4) / this.rows;
        ctx.drawImage(canvas, sx, sy, sw, sh, x * cell + ox / pw * cell, y * height + oy / ph * height, w / pw * cell, h / ph * height);
      }
    } finally { exports.ghostty_render_state_image_iterator_free(iter); }
  }

  private paint() {
    if (!this.terminal) return;
    const ctx = this.canvas.getContext("2d")!;
    const scale = devicePixelRatio || 1;
    const cell = this.fontSize * Terminal.cellWidthEm;
    const height = this.fontSize * Terminal.cellHeightEm;
    this.canvas.width = Math.ceil(this.cols * cell * scale); this.canvas.height = Math.ceil(this.rows * height * scale);
    this.canvas.style.width = `${this.cols * cell}px`; this.canvas.style.height = `${this.rows * height}px`;
    ctx.scale(scale, scale);
    check(exports.ghostty_render_state_update(this.render, this.terminal));
    const style = allocate("GhosttyStyle"), buffer = allocate("GhosttyBuffer"), colors = allocate("GhosttyRenderStateColors"), cursor = allocate("GhosttyRenderStateCursor");
    check(exports.ghostty_render_state_get(this.render, value("GhosttyRenderStateData", "COLORS"), colors));
    const rgb = (ptr: number) => `rgb(${bytes()[ptr]} ${bytes()[ptr + 1]} ${bytes()[ptr + 2]})`;
    const foreground = rgb(colors + offset("GhosttyRenderStateColors", "foreground"));
    const backgroundColor = rgb(colors + offset("GhosttyRenderStateColors", "background"));
    const cursorColor = view().getUint8(colors + offset("GhosttyRenderStateColors", "cursor_has_value")) ? rgb(colors + offset("GhosttyRenderStateColors", "cursor")) : foreground;
    this.root.parentElement!.parentElement!.style.setProperty("--term", backgroundColor);
    this.root.parentElement!.parentElement!.style.color = foreground;
    ctx.fillStyle = backgroundColor; ctx.fillRect(0, 0, this.cols * cell, this.rows * height);
    const color = (ptr: number, fallback: string) => {
      const tag = bytes()[ptr]; const data = ptr + offset("GhosttyStyleColor", "value");
      if (tag === value("GhosttyStyleColorTag", "RGB")) return rgb(data);
      if (tag === value("GhosttyStyleColorTag", "PALETTE")) return rgb(colors + offset("GhosttyRenderStateColors", "palette") + bytes()[data] * 3);
      return fallback;
    };
    const images = new Set<bigint>();
    try {
      this.paintImages(ctx, cell, height, "BELOW_BACKGROUND", images);
      for (const glyphs of [false, true]) {
        view().setUint32(this.scratch, this.rowsHandle, true);
        check(exports.ghostty_render_state_get(this.render, value("GhosttyRenderStateData", "ROW_ITERATOR"), this.scratch));
        while (exports.ghostty_render_state_row_iterator_next(this.rowsHandle)) {
          check(exports.ghostty_render_state_row_get(this.rowsHandle, value("GhosttyRenderStateRowData", "VIEWPORT_Y"), this.scratch));
          const y = view().getInt32(this.scratch, true);
          view().setUint32(this.scratch, this.cells, true);
          check(exports.ghostty_render_state_row_get(this.rowsHandle, value("GhosttyRenderStateRowData", "CELLS"), this.scratch));
          let x = 0;
          while (exports.ghostty_render_state_row_cells_next(this.cells)) {
            check(exports.ghostty_render_state_row_cells_get(this.cells, value("GhosttyRenderStateRowCellsData", "RAW"), this.scratch));
            const raw = view().getBigUint64(this.scratch, true);
            check(exports.ghostty_cell_get(raw, value("GhosttyCellData", "WIDE"), this.scratch));
            const wide = view().getInt32(this.scratch, true);
            if (wide === value("GhosttyCellWide", "SPACER_TAIL") || wide === value("GhosttyCellWide", "SPACER_HEAD")) { x++; continue; }
            const span = wide === value("GhosttyCellWide", "WIDE") ? 2 : 1;
            check(exports.ghostty_render_state_row_cells_get(this.cells, value("GhosttyRenderStateRowCellsData", "STYLE"), style));
            const flags = view().getUint16(style + offset("GhosttyStyle", "flags"), true);
            let fg = color(style, foreground), bg = backgroundColor;
            const background = exports.ghostty_render_state_row_cells_get(this.cells, value("GhosttyRenderStateRowCellsData", "BG_COLOR"), this.scratch);
            if (background === 0) bg = rgb(this.scratch); else if (background !== value("GhosttyResult", "NO_VALUE")) check(background);
            if (flags & 16) [fg, bg] = [bg, fg];
            if (!glyphs) {
              if (background === 0 || flags & 16) { ctx.fillStyle = bg; ctx.fillRect(x * cell, y * height, cell * span, height); }
              x++; continue;
            }
            view().setUint32(buffer, this.scratch + 16, true); view().setUint32(buffer + 4, 4000, true);
            check(exports.ghostty_render_state_row_cells_get(this.cells, value("GhosttyRenderStateRowCellsData", "GRAPHEMES_UTF8"), buffer));
            const len = view().getUint32(buffer + 8, true);
            const string = text.decode(bytes().subarray(this.scratch + 16, this.scratch + 16 + len));
            ctx.font = `${flags & 2 ? "italic " : ""}${flags & 1 ? "bold " : ""}${this.fontSize}px ${this.fontFamily}`;
            ctx.fillStyle = flags & 32 ? bg : fg; ctx.globalAlpha = flags & 4 ? 0.6 : 1;
            ctx.fillText(string, x * cell, (y + 0.82) * height); ctx.globalAlpha = 1;
            if ((flags >> 8) & 7) { ctx.fillRect(x * cell, (y + 0.94) * height, cell, 1); }
            if (flags & 64) ctx.fillRect(x * cell, (y + 0.5) * height, cell, 1);
            x++;
          }
        }
        this.paintImages(ctx, cell, height, glyphs ? "ABOVE_TEXT" : "BELOW_TEXT", images);
        if (!glyphs && this.searchHandle) {
          check(exports.ghostty_search_feed(this.searchHandle));
          const matches = allocate("GhosttySelectionBuffer"), selected = allocate("GhosttySelection");
          const start = allocate("GhosttyPointCoordinate"), end = allocate("GhosttyPointCoordinate");
          let selections = 0, length = 0;
          try {
            const result = exports.ghostty_search_get(this.searchHandle, value("GhosttySearchData", "VIEWPORT_MATCHES"), matches);
            if (result !== value("GhosttyResult", "OUT_OF_SPACE")) check(result);
            const count = view().getUint32(matches + offset("GhosttySelectionBuffer", "len"), true);
            length = count * types.GhosttySelection.size;
            if (length) {
              selections = exports.ghostty_wasm_alloc(length);
              view().setUint32(matches + offset("GhosttySelectionBuffer", "ptr"), selections, true);
              view().setUint32(matches + offset("GhosttySelectionBuffer", "cap"), count, true);
              check(exports.ghostty_search_get(this.searchHandle, value("GhosttySearchData", "VIEWPORT_MATCHES"), matches));
              const hasSelected = exports.ghostty_search_get(this.searchHandle, value("GhosttySearchData", "SELECTED_MATCH"), selected) === 0;
              for (let i = 0; i < count; i++) {
                const match = selections + i * types.GhosttySelection.size;
                if (exports.ghostty_terminal_point_from_grid_ref(this.terminal, match + offset("GhosttySelection", "start"), value("GhosttyPointTag", "VIEWPORT"), start) !== 0 ||
                    exports.ghostty_terminal_point_from_grid_ref(this.terminal, match + offset("GhosttySelection", "end"), value("GhosttyPointTag", "VIEWPORT"), end) !== 0) continue;
                const x1 = view().getUint16(start, true), x2 = view().getUint16(end, true);
                const y1 = view().getUint32(start + offset("GhosttyPointCoordinate", "y"), true), y2 = view().getUint32(end + offset("GhosttyPointCoordinate", "y"), true);
                let current = false;
                if (hasSelected) { check(exports.ghostty_terminal_selection_equal(this.terminal, match, selected, this.scratch)); current = !!view().getUint8(this.scratch); }
                ctx.fillStyle = foreground; ctx.globalAlpha = 0.24;
                ctx.strokeStyle = cursorColor;
                for (let y = y1; y <= Math.min(y2, this.rows - 1); y++) {
                  const x = y === y1 ? x1 : 0, width = (y === y2 ? x2 + 1 : this.cols) - x;
                  ctx.fillRect(x * cell, y * height, width * cell, height); ctx.globalAlpha = 1;
                  if (current) ctx.strokeRect(x * cell + 0.5, y * height + 0.5, width * cell - 1, height - 1);
                }
              }
            }
          } finally {
            if (selections) exports.ghostty_wasm_free(selections, length);
            free(matches, "GhosttySelectionBuffer"); free(selected, "GhosttySelection"); free(start, "GhosttyPointCoordinate"); free(end, "GhosttyPointCoordinate");
          }
        }
      }
      for (const generation of this.imageCache.keys()) if (!images.has(generation)) this.imageCache.delete(generation);
      check(exports.ghostty_render_state_get(this.render, value("GhosttyRenderStateData", "CURSOR"), cursor));
      clearTimeout(this.blinkTimer);
      if (view().getUint8(cursor + offset("GhosttyRenderStateCursor", "viewport_has_value")) && view().getUint8(cursor + offset("GhosttyRenderStateCursor", "visible"))) {
        const blinking = view().getUint8(cursor + offset("GhosttyRenderStateCursor", "blinking"));
        if (!blinking || this.cursorVisible) {
          const x = view().getUint16(cursor + offset("GhosttyRenderStateCursor", "viewport_x"), true) * cell;
          const y = view().getUint16(cursor + offset("GhosttyRenderStateCursor", "viewport_y"), true) * height;
          const shape = view().getInt32(cursor + offset("GhosttyRenderStateCursor", "visual_style"), true);
          ctx.fillStyle = cursorColor;
          if (shape === value("GhosttyCursorStyle", "BAR")) ctx.fillRect(x, y, 1.5, height);
          else if (shape === value("GhosttyCursorStyle", "UNDERLINE")) ctx.fillRect(x, y + height - 1.5, cell, 1.5);
          else if (shape === value("GhosttyCursorStyle", "BLOCK_HOLLOW")) {
            ctx.strokeStyle = ctx.fillStyle; ctx.strokeRect(x + 0.5, y + 0.5, cell - 1, height - 1);
          } else {
            ctx.globalCompositeOperation = "difference"; ctx.fillRect(x, y, cell, height); ctx.globalCompositeOperation = "source-over";
          }
        }
        if (blinking) this.blinkTimer = window.setTimeout(() => { this.cursorVisible = !this.cursorVisible; this.refresh(); }, 530);
      }
    } finally { free(style, "GhosttyStyle"); free(buffer, "GhosttyBuffer"); free(colors, "GhosttyRenderStateColors"); free(cursor, "GhosttyRenderStateCursor"); }
  }

  dispose() {
    cancelAnimationFrame(this.frame);
    clearTimeout(this.blinkTimer);
    if (!this.terminal) return;
    if (this.decoder) exports.ghostty_snapshot_decoder_free(this.decoder);
    if (this.searchHandle) exports.ghostty_search_free(this.searchHandle);
    exports.ghostty_render_state_row_cells_free(this.cells); exports.ghostty_render_state_row_iterator_free(this.rowsHandle);
    exports.ghostty_render_state_free(this.render); exports.ghostty_terminal_free(this.terminal);
    exports.ghostty_wasm_free(this.scratch, 4096); exports.__indirect_function_table.set(this.readerIndex, null);
    this.terminal = 0; this.root.remove();
  }
}
