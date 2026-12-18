// Typed commands and state with JSON defaults filled at the subscription boundary.

import { Channel, invoke } from "@tauri-apps/api/core";

import type { PairedHost, LinkState } from "./proto/model";
import type * as model from "./proto/model";
export type Host = PairedHost & Required<Pick<PairedHost, "id" | "name" | "addrs" | "machine" | "pairedAt">>;
export type LinkInfo = LinkState;

export type { ProgramStatus, Pane, Tab, PaneLayout, AutoGroupKey } from "./proto/model";
import type { TerminalEvent, TerminalOpen, TerminalCreated } from "./proto/service";

export type Workspace = Omit<model.Workspace, "groups"> & Required<Pick<model.Workspace, "tabIds">> & {
  groups: Omit<Required<model.WorkspaceGroups>, "pinned"> & {
    pinned: (model.TabGroup & Required<Pick<model.TabGroup, "collapsed">>)[];
  };
};
export type State = Omit<model.State, "workspaces"> & Required<Pick<model.State, "tabs" | "panes" | "revision">> & {
  workspaces: Workspace[];
};

export type TreeMsg =
  | { type: "state"; state: State }
  | { type: "link"; link: LinkInfo }
  | { type: "closed"; message: string | null };

export type PaneEvent = TerminalEvent;

function readState(state: model.State): State {
  state.workspaces ??= [];
  for (const workspace of state.workspaces) {
    workspace.tabIds ??= [];
    const groups = workspace.groups!;
    groups.pinned ??= [];
    for (const group of groups.pinned) group.collapsed ??= false;
    groups.autoGrouping ??= false;
    groups.autoCollapsed ??= [];
    groups.ungroupedCollapsed ??= false;
  }
  state.tabs ??= [];
  state.panes ??= [];
  for (const pane of state.panes) {
    for (const program of pane.status?.programs ?? []) program.id ??= "";
  }
  state.revision ??= "0";
  return state as State;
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

export function watch(hostId: string, onMsg: (msg: TreeMsg) => void) {
  const onEvent = new Channel<{ type: "state"; state: model.State } | Exclude<TreeMsg, { type: "state" }>>();
  onEvent.onmessage = (msg) => {
    onMsg(msg.type === "state" ? { type: "state", state: readState(msg.state) } : msg);
  };
  return invoke<number>("watch", { hostId, onEvent });
}

export const unwatch = (watch: number) => invoke<void>("unwatch", { watch });

export const alive = (hostId: string) => invoke<boolean>("alive", { hostId });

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

export const setServerSettings = (hostId: string, settings: model.ServerSettings) =>
  invoke<void>("set_server_settings", { hostId, settings });

/** Closes a pane on the machine, ending what runs in it. Not `paneClose`,
 * which only stops this phone watching one. */
export const paneKill = (hostId: string, paneId: string) =>
  invoke<void>("pane_kill", { hostId, paneId });

export const paneInput = (handle: number, input: import("./proto/service").TerminalInput) =>
  invoke<void>("pane_input", { handle, input });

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
