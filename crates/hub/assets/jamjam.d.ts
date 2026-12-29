/* tslint:disable */
/* eslint-disable */
export class JsJam {
  free(): void;
  /**
   * Decode ONE live (jam) opus packet to PCM. The LIVE envelope
   * (V|salt|seq|tag) is opened by JS via WebCrypto before calling this;
   * what arrives here is the bare opus frame. Float32Array @48k mono.
   */
  liveDecode(blob: Uint8Array): Float32Array;
  /**
   * Encode a 960-sample PCM frame for live (jam) mode.
   * Returns a Uint8Array containing just theopus frame bytes (no envelope).
   * The caller (JS) is responsible for adding the LIVE envelope via WebCrypto.
   */
  liveEncode(pcm: Float32Array): Uint8Array;
  /**
   * Pin the encoder rate (the hub broadcasts its --bitrate in Welcome).
   */
  setBitrate(bps: number): void;
  /**
   * Parse one binary down-frame and decode its payload to PCM.
   * Returns `{ n, player, pcm }` (Float32Array @48k mono, `frames`
   * samples exactly — the caller knows the grid).
   */
  decodeFrame(data: Uint8Array, frames: number): any;
  /**
   * Encode PCM (Float32Array @48k mono) into an up-frame for interval
   * `n`. Returns Uint8Array, ready for ws.send().
   */
  encodeFrame(pcm: Float32Array, n: number): Uint8Array;
  constructor();
}

export type InitInput = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

export interface InitOutput {
  readonly memory: WebAssembly.Memory;
  readonly __wbg_jsjam_free: (a: number, b: number) => void;
  readonly jsjam_decodeFrame: (a: number, b: number, c: number, d: number) => [number, number, number];
  readonly jsjam_encodeFrame: (a: number, b: number, c: number, d: number) => [number, number, number];
  readonly jsjam_liveDecode: (a: number, b: number, c: number) => [number, number, number];
  readonly jsjam_liveEncode: (a: number, b: number, c: number) => [number, number, number];
  readonly jsjam_new: () => [number, number, number];
  readonly jsjam_setBitrate: (a: number, b: number) => void;
  readonly __wbindgen_exn_store: (a: number) => void;
  readonly __externref_table_alloc: () => number;
  readonly __wbindgen_export_2: WebAssembly.Table;
  readonly __wbindgen_malloc: (a: number, b: number) => number;
  readonly __wbindgen_realloc: (a: number, b: number, c: number, d: number) => number;
  readonly __externref_table_dealloc: (a: number) => void;
  readonly __wbindgen_start: () => void;
}

export type SyncInitInput = BufferSource | WebAssembly.Module;
/**
* Instantiates the given `module`, which can either be bytes or
* a precompiled `WebAssembly.Module`.
*
* @param {{ module: SyncInitInput }} module - Passing `SyncInitInput` directly is deprecated.
*
* @returns {InitOutput}
*/
export function initSync(module: { module: SyncInitInput } | SyncInitInput): InitOutput;

/**
* If `module_or_path` is {RequestInfo} or {URL}, makes a request and
* for everything else, calls `WebAssembly.instantiate` directly.
*
* @param {{ module_or_path: InitInput | Promise<InitInput> }} module_or_path - Passing `InitInput` directly is deprecated.
*
* @returns {Promise<InitOutput>}
*/
export default function __wbg_init (module_or_path?: { module_or_path: InitInput | Promise<InitInput> } | InitInput | Promise<InitInput>): Promise<InitOutput>;
