// Live check that batch polling hands out every task exactly once while several
// workers poll the same queue, and that only waiting tasks are handed out.
//   node tests/batch_poll_live.mjs <url> [second replica url] [workflows]
// Use a throwaway database.
import assert from "node:assert/strict";

const [url, url2 = url, count = "2000"] = process.argv.slice(2);
const total = Number(count);
const name = `bp_${Date.now().toString(36)}`;
const http = async (base, method, path, body) => {
  const res = await fetch(base + path, { method, headers: { "content-type": "application/json" }, body: body && JSON.stringify(body) });
  const text = await res.text();
  assert.ok(res.status < 300, `${method} ${path}: ${res.status} ${text}`);
  try { return JSON.parse(text); } catch { return text; }
};
const each = async (items, fn) => {
  const queue = [...items];
  await Promise.all(Array.from({ length: 32 }, async () => { while (queue.length) await fn(queue.pop()); }));
};

await http(url, "POST", "/api/metadata/taskdefs", [{ name, retryCount: 0, ownerEmail: "test@example.com" }]);
await http(url, "POST", "/api/metadata/workflow", {
  name, version: 1, schemaVersion: 2, ownerEmail: "test@example.com", timeoutSeconds: 0,
  tasks: [{ name, taskReferenceName: "t", type: "SIMPLE", inputParameters: { i: "${workflow.input.i}" } }],
});
const ids = [];
await each(Array(total).keys(), async (i) => { ids[i] = await http(url, "POST", "/api/workflow", { name, version: 1, input: { i } }); });

// These are no longer waiting, but their queue entries are still there.
const cancelled = new Set(ids.slice(0, 50));
await each(cancelled, (id) => http(url, "DELETE", `/api/workflow/${id}`));

const seen = [];
let idle = 0;
await Promise.all(Array.from({ length: 16 }, async (_, w) => {
  while (seen.length < total - cancelled.size && idle < 100) {
    const tasks = await http(w % 2 ? url : url2, "GET", `/api/tasks/poll/batch/${name}?count=50&timeout=100&workerid=w${w}`);
    if (!tasks.length) idle++;
    for (const t of tasks) assert.deepEqual([t.status, t.workerId, t.pollCount, ids[t.inputData.i]], ["IN_PROGRESS", `w${w}`, 1, t.workflowInstanceId]);
    seen.push(...tasks);
  }
}));
const handedOut = new Set(seen.map((t) => t.workflowInstanceId));
console.log(`${total} workflows, ${cancelled.size} cancelled: ${seen.length} tasks handed out, ${seen.length - handedOut.size} twice, ${total - cancelled.size - handedOut.size} never`);
assert.equal(seen.length, handedOut.size);
assert.ok([...cancelled].every((id) => !handedOut.has(id)), "a cancelled task was handed out");
assert.equal(handedOut.size, total - cancelled.size);

await each(seen, (t) => http(url, "POST", "/api/tasks", { taskId: t.taskId, workflowInstanceId: t.workflowInstanceId, status: "COMPLETED", outputData: {} }));
const statuses = {};
await each(ids, async (id) => { const { status } = await http(url, "GET", `/api/workflow/${id}`); statuses[status] = (statuses[status] ?? 0) + 1; });
assert.deepEqual(statuses, { COMPLETED: total - cancelled.size, TERMINATED: cancelled.size });
console.log("ok   every task was handed out once and every workflow finished");
