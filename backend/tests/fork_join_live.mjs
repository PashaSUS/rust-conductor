// Live check that a workflow never hangs on a JOIN when its fork branches finish
// at the same moment, and that the sweeper recovers a JOIN that was missed.
//   node tests/fork_join_live.mjs http://localhost:18091 <postgres-container> [workflows]
// Use a throwaway database: it creates definitions and workflows and edits them.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { promisify } from "node:util";

const [url, pg, count = "3000"] = process.argv.slice(2);
const total = Number(count);
const run = Date.now().toString(36);
const branches = ["f1", "f2", "f3", "f4", "f5"];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sql = async (q) =>
  (await promisify(execFile)("docker", ["exec", pg, "psql", "-U", "conductor", "-tAc", q])).stdout.trim();
const http = async (method, path, body) => {
  const res = await fetch(url + path, {
    method,
    headers: { "content-type": "application/json" },
    body: body && JSON.stringify(body),
  });
  const text = await res.text();
  assert.ok(res.status < 300, `${method} ${path}: ${res.status} ${text}`);
  try { return text ? JSON.parse(text) : null; } catch { return text; } // ids are plain text
};
const status = async (id) => (await http("GET", `/api/workflow/${id}`)).status;

await http("POST", "/api/metadata/taskdefs", branches.map((b) => ({ name: `${b}_${run}`, retryCount: 0 })));
await http("POST", "/api/metadata/workflow", {
  name: `fj_${run}`, version: 1, schemaVersion: 2,
  tasks: [
    { name: "fork", taskReferenceName: "fork", type: "FORK_JOIN",
      forkTasks: branches.map((b) => [{ name: `${b}_${run}`, taskReferenceName: b, type: "SIMPLE" }]) },
    { name: "join", taskReferenceName: "join", type: "JOIN", joinOn: branches },
  ],
});

// Report all five branches of one workflow at once, so their advances collide.
const ids = [];
let started = 0;
await Promise.all(Array.from({ length: 24 }, async () => {
  while (started++ < total) {
    const id = await http("POST", "/api/workflow", { name: `fj_${run}`, version: 1, input: {} });
    ids.push(id);
    const { tasks } = await http("GET", `/api/workflow/${id}`);
    const work = tasks.filter((t) => branches.includes(t.referenceTaskName));
    assert.equal(work.length, branches.length);
    await Promise.all(work.map((t) =>
      http("POST", "/api/tasks", { taskId: t.taskId, workflowInstanceId: id, status: "COMPLETED", outputData: {} })));
  }
}));

// Shorter than the sweeper's 30 seconds, so only the engine itself can finish them.
await sleep(3000);
const stuck = Number(await sql(`SELECT count(*) FROM workflow WHERE status = 'RUNNING' AND workflow_id IN (SELECT workflow_instance_id FROM task WHERE task_def_name = 'f1_${run}')`));
console.log(`${ids.length} workflows, ${stuck} stuck on the JOIN`);

// Put one finished workflow back to the state that a missed advance leaves behind.
const id = ids[0];
await sql(`UPDATE task SET status = 'IN_PROGRESS', end_time = NULL WHERE workflow_instance_id = '${id}' AND reference_task_name = 'join'`);
await sql(`UPDATE workflow SET status = 'RUNNING', end_time = NULL, update_time = NOW() - INTERVAL '1 minute' WHERE workflow_id = '${id}'`);
assert.equal(await status(id), "RUNNING");
await http("POST", "/api/admin/requeue");
const recovered = await status(id);
console.log(`missed JOIN after a sweep: ${recovered}`);

assert.equal(stuck, 0);
assert.equal(recovered, "COMPLETED");
console.log("ok");
