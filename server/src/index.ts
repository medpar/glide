// Glide relay: rendezvous + byte relay between a Mac client and a Windows host.
//
// One Durable Object per host ID. The host keeps a signed "listen" socket open;
// a client "connect"s, the host is told and opens a signed "accept" socket for
// that session, and from then on the object forwards binary messages between
// the two sockets untouched. Payloads are end-to-end encrypted (Noise XX), so
// the relay only ever sees ciphertext.

import { DurableObject } from "cloudflare:workers";

export interface Env {
  HOSTS: DurableObjectNamespace<HostRoom>;
  ASSETS: Fetcher;
}

const ID_RE = /^[1-9]\d{8}$/;
const SID_RE = /^[A-Za-z0-9_-]{16,64}$/;
const B64_RE = /^[A-Za-z0-9_-]+$/;
const CLOCK_SKEW_S = 600;
const PAIR_TIMEOUT_MS = 12_000;
// The PC's health report, sealed on the PC to the release Mac's key (the relay
// can't read it). Only the PC bound to the ID can replace it.
const REPORT_MAX = 64 * 1024;

export default {
  async fetch(req: Request, env: Env): Promise<Response> {
    const url = new URL(req.url);
    const p = url.pathname.split("/").filter(Boolean);
    if (p[0] === "v1" && p[1] === "h" && p.length === 4) {
      if (!ID_RE.test(p[2])) return json({ error: "bad_id" }, 400);
      return env.HOSTS.get(env.HOSTS.idFromName(p[2])).fetch(req);
    }
    if (url.pathname === "/v1/ping") return new Response("ok", { headers: { "cache-control": "no-store" } });
    return env.ASSETS.fetch(req);
  },
} satisfies ExportedHandler<Env>;

type Attachment =
  | { kind: "listen" }
  | { kind: "c"; sid: string; since: number; paired: boolean }
  | { kind: "h"; sid: string };

export class HostRoom extends DurableObject<Env> {
  // sid -> socket, rebuilt lazily after hibernation.
  private peers = new Map<string, WebSocket>();

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  async fetch(req: Request): Promise<Response> {
    const url = new URL(req.url);
    const [, , id, action] = url.pathname.split("/").filter(Boolean);
    if (action === "status") return this.status();
    if (action === "report") return req.method === "POST" ? this.putReport(req, url, id) : this.getReport();
    if (req.headers.get("Upgrade")?.toLowerCase() !== "websocket") return json({ error: "upgrade_required" }, 426);
    switch (action) {
      case "listen":
        return this.listen(url, id);
      case "connect":
        return this.onConnect(req, url);
      case "accept":
        return this.accept(url, id);
    }
    return json({ error: "not_found" }, 404);
  }

  private async status(): Promise<Response> {
    const online = this.ctx.getWebSockets("listen").length > 0;
    const ver = (await this.ctx.storage.get<string>("ver")) ?? null;
    return json({ online, ver }, 200);
  }

  private async putReport(req: Request, url: URL, id: string): Promise<Response> {
    const body = await req.arrayBuffer();
    if (body.byteLength === 0 || body.byteLength > REPORT_MAX) return json({ error: "bad_size" }, 413);
    if (!(await this.ctx.storage.get<string>("pk"))) return json({ error: "unknown_host" }, 403);
    const hash = b64urlEncode(new Uint8Array(await crypto.subtle.digest("SHA-256", body)));
    const err = await this.authorize(url, "report", id, hash);
    if (err) return json({ error: err }, 403);
    await this.ctx.storage.put({ report: body, report_at: Date.now() });
    return json({ ok: true }, 200);
  }

  private async getReport(): Promise<Response> {
    const body = await this.ctx.storage.get<ArrayBuffer>("report");
    if (!body) return json({ error: "no_report" }, 404);
    const at = (await this.ctx.storage.get<number>("report_at")) ?? 0;
    return new Response(body, {
      headers: { "content-type": "application/octet-stream", "cache-control": "no-store", "x-glide-reported-at": String(at) },
    });
  }

  private async authorize(url: URL, action: string, id: string, sid: string): Promise<string | null> {
    const pk = url.searchParams.get("pk") ?? "";
    const ts = url.searchParams.get("ts") ?? "";
    const sig = url.searchParams.get("sig") ?? "";
    if (!B64_RE.test(pk) || !B64_RE.test(sig) || !/^\d{1,12}$/.test(ts)) return "bad_auth";
    if (Math.abs(Date.now() / 1000 - Number(ts)) > CLOCK_SKEW_S) return "clock_skew";
    const bound = await this.ctx.storage.get<string>("pk");
    if (bound && bound !== pk) return "key_mismatch";
    if (!(await verify(pk, `glide|${action}|${id}|${sid}|${ts}`, sig))) return "bad_signature";
    if (!bound) await this.ctx.storage.put("pk", pk);
    return null;
  }

  private async listen(url: URL, id: string): Promise<Response> {
    const err = await this.authorize(url, "listen", id, "");
    if (err) return json({ error: err }, 403);
    await this.ctx.storage.put("ver", (url.searchParams.get("ver") ?? "").slice(0, 32));
    for (const old of this.ctx.getWebSockets("listen")) safeClose(old, 4000, "replaced");
    const [client, server] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(server, ["listen"]);
    server.serializeAttachment({ kind: "listen" } satisfies Attachment);
    return new Response(null, { status: 101, webSocket: client });
  }

  private async onConnect(req: Request, url: URL): Promise<Response> {
    const sid = url.searchParams.get("sid") ?? "";
    if (!SID_RE.test(sid)) return json({ error: "bad_sid" }, 400);
    const name = (url.searchParams.get("name") ?? "").slice(0, 64);
    const [client, server] = Object.values(new WebSocketPair());
    const listeners = this.ctx.getWebSockets("listen");
    const taken = this.ctx.getWebSockets("c:" + sid).length > 0;
    this.ctx.acceptWebSocket(server, ["c:" + sid]);
    server.serializeAttachment({ kind: "c", sid, since: Date.now(), paired: false } satisfies Attachment);
    if (listeners.length === 0 || taken) {
      server.send(JSON.stringify({ t: "error", code: taken ? "busy" : "offline" }));
      safeClose(server, 4004, taken ? "busy" : "offline");
    } else {
      const ip = req.headers.get("CF-Connecting-IP") ?? "";
      const note = JSON.stringify({ t: "incoming", sid, name, ip });
      for (const l of listeners) safeSend(l, note);
      const alarm = await this.ctx.storage.getAlarm();
      if (alarm === null) await this.ctx.storage.setAlarm(Date.now() + PAIR_TIMEOUT_MS);
    }
    return new Response(null, { status: 101, webSocket: client });
  }

  private async accept(url: URL, id: string): Promise<Response> {
    const sid = url.searchParams.get("sid") ?? "";
    if (!SID_RE.test(sid)) return json({ error: "bad_sid" }, 400);
    const err = await this.authorize(url, "accept", id, sid);
    if (err) return json({ error: err }, 403);
    const waiting = this.ctx.getWebSockets("c:" + sid).find((ws) => {
      const a = ws.deserializeAttachment() as Attachment | null;
      return a?.kind === "c" && !a.paired;
    });
    if (!waiting) return json({ error: "gone" }, 410);
    const [client, server] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(server, ["h:" + sid]);
    server.serializeAttachment({ kind: "h", sid } satisfies Attachment);
    const a = waiting.deserializeAttachment() as Extract<Attachment, { kind: "c" }>;
    waiting.serializeAttachment({ ...a, paired: true });
    this.peers.set("c:" + sid, waiting);
    this.peers.set("h:" + sid, server);
    safeSend(waiting, '{"t":"ready"}');
    server.send('{"t":"ready"}');
    return new Response(null, { status: 101, webSocket: client });
  }

  private peerOf(a: Attachment): WebSocket | undefined {
    if (a.kind === "listen") return undefined;
    const tag = (a.kind === "c" ? "h:" : "c:") + a.sid;
    let ws = this.peers.get(tag);
    if (!ws) {
      ws = this.ctx.getWebSockets(tag)[0];
      if (ws) this.peers.set(tag, ws);
    }
    return ws;
  }

  async webSocketMessage(ws: WebSocket, msg: string | ArrayBuffer): Promise<void> {
    if (typeof msg === "string") return;
    const a = ws.deserializeAttachment() as Attachment | null;
    if (!a || a.kind === "listen") return;
    const peer = this.peerOf(a);
    if (peer) safeSend(peer, msg);
  }

  async webSocketClose(ws: WebSocket, code: number, reason: string): Promise<void> {
    this.dropSocket(ws);
    safeClose(ws, code === 1005 || code === 1006 ? 1000 : code, reason);
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    this.dropSocket(ws);
    safeClose(ws, 1011, "error");
  }

  private dropSocket(ws: WebSocket) {
    const a = ws.deserializeAttachment() as Attachment | null;
    if (!a || a.kind === "listen") return;
    const peer = this.peerOf(a);
    this.peers.delete("c:" + a.sid);
    this.peers.delete("h:" + a.sid);
    if (peer) {
      safeSend(peer, '{"t":"peer_closed"}');
      safeClose(peer, 1000, "peer closed");
    }
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    let next = 0;
    for (const ws of this.ctx.getWebSockets()) {
      const a = ws.deserializeAttachment() as Attachment | null;
      if (a?.kind !== "c" || a.paired) continue;
      if (now - a.since >= PAIR_TIMEOUT_MS) {
        safeSend(ws, JSON.stringify({ t: "error", code: "timeout" }));
        safeClose(ws, 4008, "timeout");
      } else {
        const due = a.since + PAIR_TIMEOUT_MS;
        next = next ? Math.min(next, due) : due;
      }
    }
    if (next) await this.ctx.storage.setAlarm(next);
  }
}

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });
}

function safeSend(ws: WebSocket, data: string | ArrayBuffer) {
  try {
    ws.send(data);
  } catch {}
}

function safeClose(ws: WebSocket, code: number, reason: string) {
  try {
    ws.close(code, reason.slice(0, 120));
  } catch {}
}

function b64urlEncode(b: Uint8Array): string {
  let s = "";
  for (const x of b) s += String.fromCharCode(x);
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function b64url(s: string): Uint8Array {
  const b = atob(s.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((s.length + 3) % 4));
  const out = new Uint8Array(b.length);
  for (let i = 0; i < b.length; i++) out[i] = b.charCodeAt(i);
  return out;
}

async function verify(pkB64: string, msg: string, sigB64: string): Promise<boolean> {
  try {
    const pk = b64url(pkB64);
    const sig = b64url(sigB64);
    if (pk.length !== 32 || sig.length !== 64) return false;
    const key = await crypto.subtle.importKey("raw", pk, { name: "Ed25519" }, false, ["verify"]);
    return await crypto.subtle.verify({ name: "Ed25519" }, key, sig, new TextEncoder().encode(msg));
  } catch {
    return false;
  }
}
