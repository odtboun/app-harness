#!/usr/bin/env node
/**
 * Local stand-in for a conversion destination (Meta CAPI / Google / your own
 * webhook). It records what actually arrived so the sandbox can prove dedup and
 * at-least-once delivery instead of claiming it.
 */
import http from "node:http";
import fs from "node:fs";
import path from "node:path";

const PORT = Number(process.env.SINK_PORT ?? 8099);
const HOST = process.env.SINK_HOST ?? "127.0.0.1";
const OUT = path.join(process.cwd(), ".data", "sink-events.jsonl");
const PUSH_OUT = path.join(process.cwd(), ".data", "sink-pushes.jsonl");
fs.mkdirSync(path.dirname(OUT), { recursive: true });

let events = [];
let pushes = [];
if (fs.existsSync(PUSH_OUT)) {
  pushes = fs
    .readFileSync(PUSH_OUT, "utf8")
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}
if (fs.existsSync(OUT)) {
  events = fs
    .readFileSync(OUT, "utf8")
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

const server = http.createServer((req, res) => {
  if (req.method === "POST" && req.url?.startsWith("/events")) {
    let body = "";
    req.on("data", (c) => (body += c));
    req.on("end", () => {
      const eventId = req.headers["x-harness-event-id"] ?? "unknown";
      const record = {
        receivedAt: new Date().toISOString(),
        eventId,
        signature: req.headers["x-leftspin-signature"] ?? null,
        raw: body,
        body: JSON.parse(body || "{}"),
      };
      events.push(record);
      fs.appendFileSync(OUT, JSON.stringify(record) + "\n");
      console.log(`[sink] ${record.body?.events?.[0]?.event_name ?? "event"} id=${eventId}`);
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ received: true }));
    });
    return;
  }
  // Expo Push Service stand-in: POST [ { to, title, body } ] -> { data: [...] }
  if (req.method === "POST" && req.url?.startsWith("/expo-push")) {
    let body = "";
    req.on("data", (c) => (body += c));
    req.on("end", () => {
      const batch = JSON.parse(body || "[]");
      const items = Array.isArray(batch) ? batch : [batch];
      for (const item of items) {
        const record = { receivedAt: new Date().toISOString(), kind: "expo", payload: item };
        pushes.push(record);
        fs.appendFileSync(PUSH_OUT, JSON.stringify(record) + "\n");
        console.log(`[sink] push → ${item.title ?? "(no title)"} to ${item.to ?? "?"}`);
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ data: items.map((_, i) => ({ status: "ok", id: String(i) })) }));
    });
    return;
  }
  if (req.method === "GET" && req.url?.startsWith("/pushes")) {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ pushes }));
    return;
  }
  if (req.method === "GET" && req.url?.startsWith("/health")) {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ ok: true, count: events.length }));
    return;
  }
  if (req.method === "GET" && req.url?.startsWith("/events")) {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ events }));
    return;
  }
  if (req.method === "DELETE") {
    events = [];
    pushes = [];
    fs.writeFileSync(OUT, "");
    fs.writeFileSync(PUSH_OUT, "");
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ ok: true }));
    return;
  }
  res.writeHead(404);
  res.end();
});

server.listen(PORT, HOST, () => {
  console.log(`[sink] conversion destination listening on http://${HOST}:${PORT}/events`);
});
