// The frontend's view of the Rust side: typed wrappers over its commands, and
// the shapes that cross the bridge. The view types mirror the mobile Rust backend.

import { Channel, invoke } from "@tauri-apps/api/core";

import type { PairedHost, LinkState } from "./proto/model";
export type Host = PairedHost & Required<Pick<PairedHost, "id" | "name" | "addrs">>;
export type LinkInfo = LinkState;

export type { AgentState, Pane, Tab, Workspace, State, PaneLayout, AutoGroupKey } from "./proto/model";
export { AgentKind, AgentStatus } from "./proto/model";
import type { State } from "./proto/model";
import type { StateEvent, TerminalEvent, TerminalOpen, TerminalCreated } from "./proto/service";

export type TreeMsg =
  | { type: "state"; event: StateEvent }
  | { type: "link"; link: LinkInfo }
  | { type: "closed"; message: string | null };

export type PaneEvent = TerminalEvent;

export function applyState(state: State, event: StateEvent): State {
  if (event.snapshot) return event.snapshot;
  for (const change of event.changes!.changes ?? []) {
    if (change.workspace) {
      const list = state.workspaces ??= [];
      const at = list.findIndex((item) => item.id === change.workspace!.id);
      if (at < 0) list.push(change.workspace); else list[at] = change.workspace;
    } else if (change.tab) {
      const list = state.tabs ??= [];
      const at = list.findIndex((item) => item.id === change.tab!.id);
      if (at < 0) list.push(change.tab); else list[at] = change.tab;
    } else if (change.pane) {
      const list = state.panes ??= [];
      const at = list.findIndex((item) => item.id === change.pane!.id);
      if (at < 0) list.push(change.pane); else list[at] = change.pane;
    } else if (change.removedWorkspaceId) state.workspaces = state.workspaces!.filter((item) => item.id !== change.removedWorkspaceId);
    else if (change.removedTabId) state.tabs = state.tabs!.filter((item) => item.id !== change.removedTabId);
    else if (change.removedPaneId) state.panes = state.panes!.filter((item) => item.id !== change.removedPaneId);
    else if (change.config) state.config = change.config;
    else if (change.access) state.access = change.access;
  }
  state.revision = event.changes!.revision;
  return state;
}

export const hosts = () => invoke<Host[]>("hosts");

export const pair = (code: string, deviceName: string) =>
  invoke<Host>("pair", { code, deviceName });

export const forget = (hostId: string) => invoke<void>("forget", { hostId });

/** Sets the style of what the page does not draw: status bar, keyboard. */
export const appearance = (style: "system" | "light" | "dark") => invoke<void>("appearance", { style });

export interface Insets {
  top: number;
  right: number;
  bottom: number;
  left: number;
}

/** What the system bars cover, in CSS pixels. Android only: zero elsewhere. */
export const insets = () => invoke<Insets>("insets");

/** The `tty7pair:` link the app was opened with and has not handled, once. */
export const openedLink = () => invoke<string | null>("opened_link");

/** Sends the app to the background, as Back from the first screen does. */
export const toBackground = () => invoke<void>("to_background");

const watches = new Map<string, {
  ready: Promise<number>;
  listeners: Map<number, (msg: TreeMsg) => void>;
  state?: State;
  link?: LinkInfo;
}>();
let nextWatch = 1;

export async function watch(hostId: string, onMsg: (msg: TreeMsg) => void) {
  let shared = watches.get(hostId);
  const id = nextWatch++;
  if (!shared) {
    const channel = new Channel<TreeMsg>();
    shared = { ready: invoke<number>("watch", { hostId, onEvent: channel }), listeners: new Map() };
    watches.set(hostId, shared);
    const current = shared;
    channel.onmessage = (msg) => {
      if (watches.get(hostId) !== current) return;
      if (msg.type === "state") {
        current.state = applyState(current.state ?? {}, msg.event);
        msg = { type: "state", event: { snapshot: current.state } };
      } else if (msg.type === "link") current.link = msg.link;
      else watches.delete(hostId);
      for (const listener of current.listeners.values()) listener(msg);
    };
    shared.ready = shared.ready.catch((error) => {
      if (watches.get(hostId) === current) watches.delete(hostId);
      throw error;
    });
  }
  shared.listeners.set(id, onMsg);
  if (shared.state) onMsg({ type: "state", event: { snapshot: shared.state } });
  if (shared.link) onMsg({ type: "link", link: shared.link });
  await shared.ready;
  return id;
}

/** Release the page's listener; navigation in the same turn keeps the stream. */
export async function unwatch(id: number) {
  for (const [host, shared] of watches) {
    if (!shared.listeners.delete(id)) continue;
    await Promise.resolve();
    if (shared.listeners.size || watches.get(host) !== shared) return;
    watches.delete(host);
    await invoke<void>("unwatch", { watch: await shared.ready });
    return;
  }
}

/** Whether the connection to a machine still gets answers. A dead one is
 * dropped, so whatever opens next dials afresh. */
export async function alive(hostId: string) {
  const shared = watches.get(hostId);
  const connected = await invoke<boolean>("alive", { hostId });
  if (!connected && shared && watches.get(hostId) === shared) {
    watches.delete(hostId);
    for (const listener of shared.listeners.values()) listener({ type: "closed", message: null });
    await invoke<void>("unwatch", { watch: await shared.ready });
  }
  return connected;
}

/** Keeps the connection up in the background while a screen holds one: `host`
 * names the machine, `null` lets go. Android only; iOS gets a short grace. */
export const keepAlive = (host: string | null) => invoke<void>("keep_alive", { host });

/** Hold early output until the terminal screen attaches its renderer. */
export async function paneOpen(hostId: string, open: TerminalOpen) {
  const pending: (ArrayBuffer | PaneEvent)[] = [];
  let receive: ((message: ArrayBuffer | PaneEvent) => void) | undefined;
  const channel = new Channel<ArrayBuffer | PaneEvent>();
  channel.onmessage = (message) => {
    if (receive) receive(message);
    else pending.push(message);
  };
  const [handle, created] = await invoke<[number, TerminalCreated | null]>("pane_open", { hostId, open, onOutput: channel });
  return {
    handle,
    created,
    bind(onOutput: (bytes: Uint8Array) => void, onEvent: (event: PaneEvent) => void) {
      receive = (message) => {
        if (message instanceof ArrayBuffer) onOutput(new Uint8Array(message));
        else onEvent(message);
      };
      for (const message of pending) receive(message);
      pending.length = 0;
    },
  };
}

export const tabClose = (hostId: string, tabId: string) =>
  invoke<void>("tab_close", { hostId, tabId });

export const setWorkspaceGroups = (hostId: string, request: import("./proto/service").SetWorkspaceGroupsRequest) =>
  invoke<import("./proto/model").Workspace>("set_workspace_groups", { hostId, request });

/** Closes a pane on the machine, ending what runs in it. Not `paneClose`,
 * which only stops this phone watching one. */
export const paneKill = (hostId: string, paneId: string) =>
  invoke<void>("pane_kill", { hostId, paneId });

export type PaneInput =
  | { type: "raw" | "paste"; data: string }
  | { type: "key"; key: { key: string; keyChar?: string; modifiers?: { shift?: boolean; alt?: boolean; control?: boolean; platform?: boolean } } };

export const paneInput = (handle: number, input: PaneInput) =>
  invoke<void>("pane_input", { handle, input });

/** Run the pane at `size`, the phone's grid; `null` gives it back. */
export const paneLease = (handle: number, size: { cols: number; rows: number } | null) =>
  invoke<void>("pane_lease", { handle, size });

/** Streams the selected file to its server without buffering the whole file. */
export async function upload(hostId: string, file: File): Promise<string> {
  const id = await invoke<number>("upload_start", { hostId, name: file.name, size: file.size });
  try {
    for (let offset = 0; offset < file.size; offset += 256 * 1024) {
      const bytes = new Uint8Array(await file.slice(offset, offset + 256 * 1024).arrayBuffer());
      await invoke<void>("upload_chunk", bytes, { headers: { "x-upload": String(id) } });
    }
    return await invoke<string>("upload_finish", { id });
  } catch (error) {
    await invoke<void>("upload_abort", { id }).catch(() => {});
    throw error;
  }
}

export const paneClose = (handle: number) => invoke<void>("pane_close", { handle });
