// Live scheduler check against two replicas that share one database.
//   node tests/scheduler_live.mjs http://localhost:18091 http://localhost:18092 <postgres-container>
// Use a throwaway database: it creates schedules and workflows. Takes about 70 seconds.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";

const [a, b, pg] = process.argv.slice(2);
const run = Date.now().toString(36);
const workflow = `sched_${run}`;
const late = `sched_late_${run}`;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sql = (q) =>
  execFileSync("docker", ["exec", pg, "psql", "-U", "conductor", "-tAc", q], { encoding: "utf8" }).trim();
const http = async (method, url, body) => {
  const res = await fetch(url, {
    method,
    headers: { "content-type": "application/json" },
    body: body && JSON.stringify(body),
  });
  const text = await res.text();
  return { status: res.status, body: text.startsWith("{") || text.startsWith("[") ? JSON.parse(text) : text };
};
const define = async (name) => {
  const task = { name: "noop", taskReferenceName: "noop", type: "SIMPLE", inputParameters: {} };
  const res = await http("POST", `${a}/api/metadata/workflow`, { name, version: 1, schemaVersion: 2, tasks: [task] });
  assert.ok(res.status < 300, JSON.stringify(res));
};
const id = (name) => `${name}-${run}`;
const post = (name, fields) =>
  http("POST", `${a}/api/schedule`, { scheduleId: id(name), name, workflowName: workflow, workflowInput: { x: 1 }, ...fields });
const get = async (name) => (await http("GET", `${b}/api/schedule/${id(name)}`)).body;
const count = (name) => Number(sql(`select count(*) from workflow where correlation_id = 'schedule:${id(name)}'`));
const check = async (name, fn) => {
  await fn();
  console.log("ok  ", name);
};

await define(workflow);

await check("bad schedules are rejected", async () => {
  for (const f of [
    {},
    { cronExpression: "* * * * *", runAt: Date.now() },
    { cronExpression: "nope" },
    { cronExpression: "0 0 * * *", timezone: "Mars/Olympus" },
    { runAt: Date.now(), misfireGraceSeconds: -1 },
  ]) assert.equal((await post("bad", f)).status, 400, JSON.stringify(f));
});

await check("a monthly schedule has a next run", async () => {
  const { body } = await post("monthly", { cronExpression: "0 9 1 * *", timezone: "Europe/Belgrade" });
  assert.ok(body.nextRunAt > Date.now());
});

const minute = post("minute", { cronExpression: "* * * * *" });
const runAt = Date.now() + 8000;
await post("once", { runAt });
await Promise.all(Array.from({ length: 30 }, (_, i) => post(`burst${i}`, { runAt })));
await post("late", { runAt: Date.now() - 3600_000 });
await post("expired", { runAt: Date.now() - 3600_000, misfireGraceSeconds: 60 });
await post("retry", { runAt: Date.now(), workflowName: late });
await minute;
sql(`update scheduled_workflow set enabled = false, next_run_at = now() - interval '3 days' where schedule_id = '${id("monthly")}'`);
assert.equal((await http("PUT", `${a}/api/schedule/${id("monthly")}/enable`)).status, 200);
await sleep(runAt - Date.now() + 2500);

await check("a one-time schedule starts once, on time, and finishes", async () => {
  assert.equal(count("once"), 1);
  const delay = Number(sql(`select extract(epoch from start_time) * 1000 - ${runAt} from workflow where correlation_id = 'schedule:${id("once")}'`));
  assert.ok(delay >= 0 && delay < 1500, `started ${delay} ms after the planned time`);
  console.log(`      started ${Math.round(delay)} ms after the planned time`);
  const s = await get("once");
  assert.deepEqual([s.enabled, s.nextRunAt ?? null, s.lastError ?? null], [false, null, null]);
  const input = JSON.parse(sql(`select input from workflow where correlation_id = 'schedule:${id("once")}'`));
  assert.deepEqual(input, { x: 1, _schedule: { scheduleId: id("once"), scheduledTime: runAt } });
});
await check("30 schedules due together start exactly 30 workflows", async () => {
  const counts = Array.from({ length: 30 }, (_, i) => count(`burst${i}`));
  assert.ok(counts.every((n) => n === 1), counts.join());
});
await check("a finished one-time schedule cannot be re-enabled or re-run by posting it again", async () => {
  assert.equal((await http("PUT", `${a}/api/schedule/${id("once")}/enable`)).status, 409);
  await post("once", { runAt });
  await sleep(6000);
  assert.equal(count("once"), 1);
});
await check("a crash after the start does not start the workflow twice", async () => {
  sql(`update scheduled_workflow set enabled = true, next_run_at = run_at where schedule_id = '${id("once")}'`);
  await sleep(6000);
  assert.equal(count("once"), 1);
  assert.equal((await get("once")).enabled, false);
});
await check("a new time runs it again", async () => {
  await post("once", { runAt: Date.now() });
  await sleep(6000);
  assert.equal(count("once"), 2);
});
await check("late runs start unless the grace has passed", async () => {
  assert.equal(count("late"), 1);
  assert.equal(count("expired"), 0);
  assert.match((await get("expired")).lastError, /too late/);
});
await check("re-enabling a stale cron schedule does not fire it", async () => assert.equal(count("monthly"), 0));
await check("a failed start is kept, then retried", async () => {
  const s = await get("retry");
  assert.ok(s.enabled && s.nextRunAt && s.lastError, JSON.stringify(s));
  await define(late);
  for (let i = 0; i < 70 && count("retry") === 0; i++) await sleep(1000);
  assert.equal(count("retry"), 1);
  await sleep(500);
  assert.equal((await get("retry")).lastError ?? null, null);
});
await check("an every-minute schedule starts one workflow per minute", async () => {
  const [total, distinct] = sql(
    `select count(*), count(distinct input->'_schedule'->>'scheduledTime') from workflow where correlation_id = 'schedule:${id("minute")}'`,
  ).split("|").map(Number);
  assert.ok(total >= 1 && total === distinct, `${total} runs, ${distinct} minutes`);
});
for (const s of (await http("GET", `${a}/api/schedule`)).body)
  if (s.scheduleId.endsWith(run)) await http("DELETE", `${a}/api/schedule/${s.scheduleId}`);
