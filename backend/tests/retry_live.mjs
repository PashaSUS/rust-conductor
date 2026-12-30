// Live check of task retries and workflow outputParameters against two replicas
// that share one database.
//   node tests/retry_live.mjs http://localhost:18091 http://localhost:18092 <postgres-container>
// Use a throwaway database: it creates definitions and workflows and edits task
// times. Takes about 10 seconds. The replicas must be able to reach this machine
// on localhost.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createServer } from "node:http";
import { promisify } from "node:util";

const [a, b, pg] = process.argv.slice(2);
const run = Date.now().toString(36);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sql = async (q) =>
  (await promisify(execFile)("docker", ["exec", pg, "psql", "-U", "conductor", "-tAc", q])).stdout.trim();
const http = async (method, url, body) => {
  const res = await fetch(url, {
    method,
    headers: { "content-type": "application/json" },
    body: body && JSON.stringify(body),
  });
  const text = await res.text();
  assert.ok(res.status < 300, `${method} ${url}: ${res.status} ${text}`);
  try { return text ? JSON.parse(text) : null; } catch { return text; } // ids are plain text
};
const n = (name) => `${name}_${run}`;
const task = (name, more) => ({ name: n(name), taskReferenceName: name, type: "SIMPLE", ...more });
const taskDef = (name, fields) => http("POST", `${a}/api/metadata/taskdefs`, [{ name: n(name), ...fields }]);
const start = async (name, tasks, { input = {}, ...def } = {}) => {
  await http("POST", `${a}/api/metadata/workflow`, { name: n(name), version: 1, schemaVersion: 2, tasks, ...def });
  return http("POST", `${a}/api/workflow`, { name: n(name), version: 1, input });
};
const get = (id) => http("GET", `${b}/api/workflow/${id}`);
const pollOnce = (name, host = a) => http("GET", `${host}/api/tasks/poll/${n(name)}?workerid=w`);
const poll = async (name, ms = 8000) => {
  for (const end = Date.now() + ms; Date.now() < end; ) {
    const t = await pollOnce(name);
    if (t) return t;
  }
  throw new Error(`nothing to poll for ${name}`);
};
const report = (t, status, more = {}, host = a) =>
  http("POST", `${host}/api/tasks`, { taskId: t.taskId, workflowInstanceId: t.workflowInstanceId, status, ...more });
const until = async (id, status, ms = 12000) => {
  let wf;
  for (const end = Date.now() + ms; Date.now() < end; await sleep(200)) {
    wf = await get(id);
    if (wf.status === status) return wf;
  }
  throw new Error(`${id} is ${wf.status}, expected ${status}: ${JSON.stringify(wf.tasks.map((t) => [t.referenceTaskName, t.status, t.retryCount]))}`);
};
const attempts = (wf, ref) =>
  wf.tasks.filter((t) => t.referenceTaskName === ref).map((t) => [t.status, t.retryCount, t.retried]);
const sweep = () => http("POST", `${a}/api/admin/requeue`);

let calls = 0;
const flaky = createServer((_, res) => {
  res.writeHead(++calls < 3 ? 503 : 200, { "content-type": "application/json" });
  res.end(JSON.stringify({ calls }));
});
await new Promise((r) => flaky.listen(0, "127.0.0.1", r));

const checks = {
  "a failing task is retried after its delay until it succeeds": async () => {
    await taskDef("basic", { retryCount: 5, retryDelaySeconds: 1, retryLogic: "LINEAR_BACKOFF", backoffScaleFactor: 2 });
    const id = await start("basic", [task("basic", { inputParameters: { v: "${workflow.input.v}" } })], { input: { v: 4 } });
    const first = await poll("basic");
    await report(first, "FAILED", { reasonForIncompletion: "boom" });
    let failedAt = Date.now();
    assert.equal(await pollOnce("basic"), null, "polled before the delay ended");
    const second = await poll("basic");
    assert.ok(Date.now() - failedAt >= 1900, `retried after ${Date.now() - failedAt} ms, expected 2 s`);
    assert.deepEqual([second.retryCount, second.inputData], [1, { v: 4 }]);
    await report(second, "FAILED");
    failedAt = Date.now();
    const third = await poll("basic");
    assert.ok(Date.now() - failedAt >= 3900, `retried after ${Date.now() - failedAt} ms, expected 4 s`);
    await report(third, "COMPLETED", { outputData: { done: true } });
    const wf = await until(id, "COMPLETED");
    assert.deepEqual(attempts(wf, "basic"), [["FAILED", 0, true], ["FAILED", 1, true], ["COMPLETED", 2, false]]);
    assert.equal(wf.tasks[1].retriedTaskId, first.taskId);
    assert.deepEqual(wf.output, { done: true });
  },
  "the workflow fails when retries run out": async () => {
    await taskDef("exhaust", { retryCount: 1, retryDelaySeconds: 0 });
    const id = await start("exhaust", [task("exhaust")]);
    await report(await poll("exhaust"), "FAILED", { reasonForIncompletion: "one" });
    await report(await poll("exhaust"), "FAILED", { reasonForIncompletion: "two" });
    const wf = await until(id, "FAILED");
    assert.match(wf.reasonForIncompletion, /^Task [0-9a-f-]{36} failed with status: FAILED and reason: 'two'$/);
    assert.deepEqual(attempts(wf, "exhaust"), [["FAILED", 0, true], ["FAILED", 1, false]]);
  },
  "a terminal error, no definition, or an override of 0 fails at once": async () => {
    await taskDef("terminal", { retryCount: 5, retryDelaySeconds: 0 });
    await taskDef("override", { retryCount: 5, retryDelaySeconds: 0 });
    for (const [name, status, more] of [
      ["terminal", "FAILED_WITH_TERMINAL_ERROR"],
      ["undefined", "FAILED"],
      ["override", "FAILED", { retryCount: 0 }],
    ]) {
      const id = await start(name, [task(name, more)]);
      await report(await poll(name), status);
      assert.equal((await until(id, "FAILED", 2000)).tasks.length, 1, name);
    }
  },
  "a definition without retryCount retries 3 times, 60 s apart": async () => {
    await taskDef("defaults", {});
    const id = await start("defaults", [task("defaults")]);
    await report(await poll("defaults"), "FAILED");
    const wf = await get(id);
    assert.equal(wf.status, "RUNNING");
    assert.equal(wf.tasks[1].callbackAfterSeconds, 60);
  },
  "20 reports of one failure make one retry": async () => {
    await taskDef("dupes", { retryCount: 5, retryDelaySeconds: 1 });
    const id = await start("dupes", [task("dupes")]);
    const t = await poll("dupes");
    await Promise.all(Array.from({ length: 20 }, (_, i) => report(t, "FAILED", {}, i % 2 ? a : b)));
    assert.deepEqual(attempts(await get(id), "dupes"), [["FAILED", 0, true], ["SCHEDULED", 1, false]]);
    await report(await poll("dupes"), "COMPLETED");
    await until(id, "COMPLETED");
  },
  "a timed-out task is retried, and its late result is ignored": async () => {
    await taskDef("slow", { retryCount: 1, retryDelaySeconds: 0 });
    const id = await start("slow", [task("slow")]);
    const late = await poll("slow");
    await sql(`update task set start_time = now() - interval '11 minutes', update_time = now() - interval '11 minutes' where task_id = '${late.taskId}'`);
    await sweep();
    await report(late, "COMPLETED", { outputData: { from: "late" } });
    const second = await poll("slow");
    // The superseded attempt is old enough for the sweeper's failed-task check
    await sql(`update task set update_time = now() - interval '5 minutes' where task_id = '${late.taskId}'`);
    await sweep();
    const wf = await get(id);
    assert.equal(wf.status, "RUNNING");
    assert.deepEqual(attempts(wf, "slow"), [["TIMED_OUT", 0, true], ["IN_PROGRESS", 1, false]]);
    await sql(`update task set start_time = now() - interval '11 minutes', update_time = now() - interval '11 minutes' where task_id = '${second.taskId}'`);
    await sweep();
    await until(id, "TIMED_OUT");
  },
  "timeoutPolicy TIME_OUT_WF does not retry a timeout": async () => {
    await taskDef("strict", { retryCount: 5, retryDelaySeconds: 0, timeoutPolicy: "TIME_OUT_WF" });
    const id = await start("strict", [task("strict")]);
    const t = await poll("strict");
    await sql(`update task set start_time = now() - interval '11 minutes', update_time = now() - interval '11 minutes' where task_id = '${t.taskId}'`);
    await sweep();
    assert.equal((await until(id, "TIMED_OUT")).tasks.length, 1);
  },
  "a delayed retry is not queued early": async () => {
    await taskDef("early", { retryCount: 1, retryDelaySeconds: 600 });
    const id = await start("early", [task("early")]);
    await report(await poll("early"), "FAILED");
    await http("PUT", `${a}/api/workflow/${id}/pause`);
    await http("PUT", `${a}/api/workflow/${id}/resume`);
    await http("POST", `${a}/api/admin/task/${n("early")}/requeuetasks`);
    await sweep();
    await sleep(1500);
    assert.equal(await pollOnce("early"), null);
  },
  "a retry waits while the workflow is paused": async () => {
    await taskDef("paused", { retryCount: 1, retryDelaySeconds: 0 });
    const id = await start("paused", [task("paused")]);
    const t = await poll("paused");
    await http("PUT", `${a}/api/workflow/${id}/pause`);
    await report(t, "FAILED");
    await sleep(2500);
    assert.equal(await pollOnce("paused"), null);
    await http("PUT", `${a}/api/workflow/${id}/resume`);
    await report(await poll("paused"), "COMPLETED");
    await until(id, "COMPLETED");
  },
  "terminating the workflow cancels a waiting retry": async () => {
    await taskDef("killed", { retryCount: 1, retryDelaySeconds: 1 });
    const id = await start("killed", [task("killed")]);
    await report(await poll("killed"), "FAILED");
    await http("DELETE", `${a}/api/workflow/${id}`);
    await sleep(2500);
    assert.equal(await pollOnce("killed"), null);
    assert.deepEqual(attempts(await get(id), "killed"), [["FAILED", 0, true], ["CANCELED", 1, false]]);
  },
  "a retry in a fork branch still lets the join finish": async () => {
    await taskDef("left", { retryCount: 2, retryDelaySeconds: 0 });
    const id = await start("fork", [
      { name: "f", taskReferenceName: "f", type: "FORK_JOIN", forkTasks: [[task("left")], [task("right")]] },
      { name: "j", taskReferenceName: "j", type: "JOIN", joinOn: ["left", "right"] },
    ]);
    await report(await poll("left"), "FAILED");
    await report(await poll("right"), "COMPLETED");
    await report(await poll("left"), "COMPLETED");
    await until(id, "COMPLETED");
  },
  "tasks of a dynamic fork are retried": async () => {
    await taskDef("dyn", { retryCount: 1, retryDelaySeconds: 0 });
    const id = await start("dynfork", [
      { name: "d", taskReferenceName: "d", type: "FORK_JOIN_DYNAMIC", dynamicForkJoinTasksParam: "list", inputParameters: { list: "${workflow.input.list}" } },
      { name: "dj", taskReferenceName: "dj", type: "JOIN" },
    ], { input: { list: [{ taskReferenceName: "d1", name: n("dyn"), type: "SIMPLE", input: {} }] } });
    await report(await poll("dyn"), "FAILED");
    await report(await poll("dyn"), "COMPLETED");
    await until(id, "COMPLETED");
  },
  "tasks in a loop body are retried": async () => {
    await taskDef("body", { retryCount: 1, retryDelaySeconds: 1 });
    const worker = (async () => {
      await report(await poll("body"), "FAILED");
      await report(await poll("body"), "COMPLETED", { outputData: { result: false } });
    })();
    const id = await start("loop", [
      { name: "l", taskReferenceName: "l", type: "DO_WHILE", loopCondition: "last", loopOver: [task("body")] },
    ]);
    await worker;
    const wf = await get(id);
    assert.deepEqual(attempts(wf, "body__1"), [["FAILED", 0, true], ["COMPLETED", 1, false]]);
    assert.equal(attempts(wf, "l")[0][0], "COMPLETED");
  },
  "an HTTP task is retried": async () => {
    await taskDef("call", { retryCount: 3, retryDelaySeconds: 1, retryOnErrors: ["503"] });
    const uri = `http://127.0.0.1:${flaky.address().port}/`;
    const id = await start("httpwf", [task("call", { type: "HTTP", inputParameters: { http_request: { uri } } })]);
    const wf = await until(id, "COMPLETED");
    assert.deepEqual(attempts(wf, "call").map(([s]) => s), ["FAILED", "FAILED", "COMPLETED"]);
    assert.equal(wf.output.response.body.calls, 3);
  },
  "failing by reference name is retried": async () => {
    await taskDef("byref", { retryCount: 1, retryDelaySeconds: 0 });
    const id = await start("byref", [task("byref")]);
    await poll("byref");
    await http("POST", `${a}/api/tasks/${id}/byref/FAILED`, {});
    await poll("byref");
    await http("POST", `${a}/api/tasks/${id}/byref/COMPLETED`, { ok: 1 });
    assert.deepEqual((await until(id, "COMPLETED")).output, { ok: 1 });
  },
  "an optional task that fails for good lets the workflow continue": async () => {
    await taskDef("opt", { retryCount: 1, retryDelaySeconds: 0 });
    const id = await start("opt", [task("opt", { optional: true }), task("after", { inputParameters: { got: "${opt.output.partial}" } })]);
    await report(await poll("opt"), "FAILED");
    await report(await poll("opt"), "FAILED", { outputData: { partial: 5 }, reasonForIncompletion: "boom" });
    const after = await poll("after");
    assert.deepEqual(after.inputData, { got: 5 });
    await report(after, "COMPLETED");
    const wf = await until(id, "COMPLETED");
    assert.deepEqual(attempts(wf, "opt"), [["FAILED", 0, true], ["COMPLETED_WITH_ERRORS", 1, false]]);
    assert.equal(wf.tasks[1].reasonForIncompletion, "boom");
  },
  "an optional terminal error, also by reference name, does not stop the workflow": async () => {
    const id = await start("optterm", [task("optterm", { optional: true }), task("optref", { optional: true })]);
    await report(await poll("optterm"), "FAILED_WITH_TERMINAL_ERROR");
    await poll("optref");
    await http("POST", `${a}/api/tasks/${id}/optref/FAILED`, {});
    await until(id, "COMPLETED");
  },
  "an optional timeout does not stop the workflow": async () => {
    const id = await start("optslow", [task("optslow", { optional: true }), task("optnext")]);
    const t = await poll("optslow");
    await sql(`update task set start_time = now() - interval '11 minutes', update_time = now() - interval '11 minutes' where task_id = '${t.taskId}'`);
    await sweep();
    await report(await poll("optnext"), "COMPLETED");
    await until(id, "COMPLETED");
  },
  "a join does not wait for a failed optional branch": async () => {
    const id = await start("optfork", [
      { name: "of", taskReferenceName: "of", type: "FORK_JOIN", forkTasks: [[task("must")], [task("may", { optional: true })]] },
      { name: "oj", taskReferenceName: "oj", type: "JOIN", joinOn: ["must", "may"] },
      task("joined"),
    ]);
    await report(await poll("may"), "FAILED");
    assert.equal((await get(id)).status, "RUNNING");
    await report(await poll("must"), "COMPLETED");
    await report(await poll("joined"), "COMPLETED");
    await until(id, "COMPLETED");
  },
  "a failed optional task does not stop a loop": async () => {
    const worker = (async () => report(await poll("optbody"), "FAILED"))();
    const id = await start("optloop", [
      { name: "ol", taskReferenceName: "ol", type: "DO_WHILE", loopCondition: "false", loopOver: [task("optbody", { optional: true })] },
    ]);
    await worker;
    const wf = await get(id);
    assert.equal(attempts(wf, "ol")[0][0], "COMPLETED");
    assert.equal(attempts(wf, "optbody__1")[0][0], "COMPLETED_WITH_ERRORS");
  },
  "an optional sub-workflow that fails or is terminated does not stop its parent": async () => {
    await http("POST", `${a}/api/metadata/workflow`, { name: n("optchild"), version: 1, schemaVersion: 2, tasks: [task("inner")] });
    for (const end of ["fail", "terminate"]) {
      const next = `optafter${end}`;
      const id = await start(`optparent${end}`, [
        { name: "os", taskReferenceName: "os", type: "SUB_WORKFLOW", optional: true, subWorkflowParam: { name: n("optchild"), version: 1 } },
        task(next),
      ]);
      const inner = await poll("inner");
      if (end === "fail") await report(inner, "FAILED");
      else {
        await http("DELETE", `${a}/api/workflow/${inner.workflowInstanceId}`);
        await http("PUT", `${a}/api/workflow/${id}/decide`);
      }
      await report(await poll(next), "COMPLETED");
      await until(id, "COMPLETED");
    }
  },
  "outputParameters shape the output, also as seen by a parent": async () => {
    const child = [
      task("one"),
      { name: "s", taskReferenceName: "s", type: "SWITCH", caseValueParam: "kind", inputParameters: { kind: "${workflow.input.kind}" },
        decisionCases: { a: [task("two")], b: [task("never")] } },
    ];
    await http("POST", `${a}/api/metadata/workflow`, {
      name: n("child"), version: 1, schemaVersion: 2, tasks: child,
      outputParameters: { id: "${one.output.id}", in: "${workflow.input.kind}", none: "${never.output.x}", text: "id ${one.output.id}", wf: "${workflow.workflowId}" },
    });
    const id = await start("parent", [
      { name: "sub", taskReferenceName: "sub", type: "SUB_WORKFLOW", subWorkflowParam: { name: n("child"), version: 1 }, inputParameters: { kind: "${workflow.input.kind}" } },
    ], { input: { kind: "a" }, outputParameters: { childId: "${sub.output.id}" } });
    await report(await poll("one"), "COMPLETED", { outputData: { id: 9 } });
    const t = await poll("two");
    await report(t, "COMPLETED", { outputData: { raw: true } });
    const parent = await until(id, "COMPLETED");
    const expected = { id: 9, in: "a", none: null, text: "id 9", wf: t.workflowInstanceId };
    assert.deepEqual((await get(t.workflowInstanceId)).output, expected);
    assert.deepEqual(parent.tasks[0].outputData, { ...expected, subWorkflowId: t.workflowInstanceId });
    assert.deepEqual(parent.output, { childId: 9 });
  },
};

// Each check uses its own task names, so they can run together.
const results = await Promise.allSettled(Object.values(checks).map((fn) => fn()));
Object.keys(checks).forEach((name, i) => {
  const failed = results[i].status === "rejected";
  console.log(failed ? "FAIL" : "ok  ", name);
  if (failed) console.log(results[i].reason);
});
flaky.close();
process.exitCode = results.some((r) => r.status === "rejected") ? 1 : 0;
