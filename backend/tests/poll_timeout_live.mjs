// Checks that a task is not lost when it arrives just as a poll gives up waiting.
// Many polls on empty queues end together while tasks arrive; whatever is handed
// out by no poll is lost until the sweeper finds it. Run the backend with
// SWEEPER_MIN_INTERVAL_SECS=600, or the sweeper hides the losses.
//
//   node tests/poll_timeout_live.mjs http://localhost:8080 [queues] [polls] [tasks]
import http from "node:http"; const [base, Q = "20", P = "20", W = "60"] = process.argv.slice(2);
const agent = new http.Agent({ keepAlive: true, maxSockets: 1500 });
const call = (method, path, body) => new Promise((ok, no) => { const d = body && JSON.stringify(body); const r = http.request(base + path, { method, agent, headers: d ? { "content-type": "application/json", "content-length": Buffer.byteLength(d) } : {} }, (s) => { let t = ""; s.on("data", (x) => (t += x)); s.on("end", () => s.statusCode < 300 ? ok(t) : no(new Error(path + " " + s.statusCode + t))); }); r.on("error", no); r.end(d); });
const id = "polltimeout" + Date.now().toString(36), sleep = (ms) => new Promise((r) => setTimeout(r, ms)); let started = 0, got = 0, err = 0, first = "";
const names = Array.from({ length: +Q }, (_, i) => id + "_" + i); const bad = (e) => { err++; first ||= e.message; };
await call("POST", "/api/metadata/taskdefs", names.map((name) => ({ name, retryCount: 0, ownerEmail: "t@example.com" })));
for (const name of names) await call("POST", "/api/metadata/workflow", { name, version: 1, schemaVersion: 2, ownerEmail: "t@example.com", timeoutSeconds: 0, tasks: [{ name, taskReferenceName: "a", type: "SIMPLE" }] });
const poll = async (n) => { try { const l = JSON.parse(await call("GET", `/api/tasks/poll/batch/${n}?count=1&timeout=500&workerid=w`) || "[]").length; got += l; return l; } catch (e) { bad(e); return 0; } };
for (let round = 0; round < 8; round++) await Promise.all(names.map(async (n) => {
  const ps = Array.from({ length: +P }, () => poll(n)); await sleep(470);
  await Promise.all(Array.from({ length: +W }, async (_, i) => { await sleep(i); try { await call("POST", "/api/workflow", { name: n, version: 1, input: {} }); started++; } catch (e) { bad(e); } }));
  await Promise.all(ps); }));
let empty = 0; while (empty < 3) { const g = (await Promise.all(names.flatMap((n) => Array.from({ length: 10 }, () => poll(n))))).reduce((a, b) => a + b); empty = g ? 0 : empty + 1; }
console.log(`started ${started}, handed out ${got}, missing ${started - got}, errors ${err} ${first.slice(0, 150)}`); process.exit(started === got && !err ? 0 : 1);
