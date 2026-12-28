// Live check of REST endpoints against what Conductor OSS does, so it can run
// against either server. Needs no worker and takes a few seconds.
//   node tests/api_live.mjs http://localhost:18091
// Use a throwaway database. Conductor 3.34.12 fails the search check on its Postgres
// index, which does not implement search-v2.
import assert from "node:assert/strict";

const url = process.argv[2];
const run = Date.now().toString(36);
const n = (name) => `${name}_${run}`;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const call = async (method, path, body, type = "application/json") => {
  const res = await fetch(url + path, { method, headers: { "content-type": type }, body: body === undefined ? undefined : typeof body === "string" ? body : JSON.stringify(body) });
  const text = await res.text();
  let json;
  try { json = JSON.parse(text); } catch { json = undefined; }
  return { status: res.status, type: res.headers.get("content-type") ?? "", text, json };
};
const ok = async (...args) => {
  const r = await call(...args);
  assert.ok(r.status < 300, `${args[0]} ${args[1]}: ${r.status} ${r.text.slice(0, 200)}`);
  return r;
};
const get = async (path) => (await ok("GET", path)).json;
const eventually = async (check, ms = 15000) => {
  for (const end = Date.now() + ms; ; await sleep(200)) {
    try { return await check(); } catch (e) { if (Date.now() > end) throw e; }
  }
};
const def = (name, version = 1, more = {}) => ({
  name: n(name), version, schemaVersion: 2, ownerEmail: "test@example.com", timeoutSeconds: 0,
  tasks: [{ name: n(`${name}_t`), taskReferenceName: "t", type: "SIMPLE" }, { name: n(`${name}_u`), taskReferenceName: "u", type: "SIMPLE" }], ...more,
});
const register = async (name) => {
  await ok("POST", "/api/metadata/taskdefs", ["t", "u"].map((t) => ({ name: n(`${name}_${t}`), retryCount: 0, ownerEmail: "test@example.com" })));
  await ok("POST", "/api/metadata/workflow", def(name));
};
const start = async (name, more = {}) => (await ok("POST", "/api/workflow", { name: n(name), version: 1, input: {}, ...more })).text;
const poll = (name) => eventually(async () => {
  const r = await ok("GET", `/api/tasks/poll/${n(name)}?workerid=w1`);
  assert.equal(r.status, 200);
  return r.json;
});

const checks = {
  "definitions are listed by name and version": async () => {
    await register("defs");
    await ok("POST", "/api/metadata/workflow", def("defs", 3));
    assert.ok((await get("/api/metadata/workflow/names")).includes(n("defs")));
    assert.deepEqual((await get(`/api/metadata/workflow/${n("defs")}/versions`)).map((v) => [v.name, v.version]), [[n("defs"), 1], [n("defs"), 3]]);
    assert.deepEqual((await get("/api/metadata/workflow/names-and-versions"))[n("defs")].map((v) => v.version), [1, 3]);
    assert.deepEqual((await get("/api/metadata/workflow/latest-versions")).filter((d) => d.name === n("defs")).map((d) => d.version), [3]);
  },
  "an existing definition is only replaced with overwrite=true": async () => {
    await register("over");
    assert.equal((await call("POST", "/api/metadata/workflow", def("over", 1, { description: "new" }))).status, 409);
    await ok("POST", "/api/metadata/workflow?overwrite=true", def("over", 1, { description: "new" }));
    assert.equal((await get(`/api/metadata/workflow/${n("over")}`)).description, "new");
  },
  "a start without a version runs the latest one": async () => {
    await register("latest");
    await ok("POST", "/api/metadata/workflow", def("latest", 2));
    const { text } = await ok("POST", "/api/workflow", { name: n("latest"), input: {} });
    assert.equal((await get(`/api/workflow/${text}`)).workflowVersion, 2);
    const byName = await ok("POST", `/api/workflow/${n("latest")}`, {});
    assert.equal((await get(`/api/workflow/${byName.text}`)).workflowVersion, 2);
  },
  "ids are plain text": async () => {
    await register("plain");
    const r = await ok("POST", "/api/workflow", { name: n("plain"), version: 1, input: {} });
    assert.match(r.type, /text\/plain/);
    assert.match(r.text, /^[0-9a-f-]{36}$/);
    const byRef = await ok("POST", `/api/tasks/${r.text}/t/COMPLETED`, {});
    assert.match(byRef.type, /text\/plain/);
  },
  "workflows are found by correlation id": async () => {
    await register("corr");
    const [a, b, c] = [await start("corr", { correlationId: n("c1") }), await start("corr", { correlationId: n("c2") }), await start("corr", { correlationId: n("c2") })];
    await ok("DELETE", `/api/workflow/${c}`);
    const ids = (list) => list.map((w) => w.workflowId).sort();
    await eventually(async () => {
      assert.deepEqual(ids(await get(`/api/workflow/${n("corr")}/correlated/${n("c2")}`)), [b]);
      assert.deepEqual(ids(await get(`/api/workflow/${n("corr")}/correlated/${n("c2")}?includeClosed=true`)), [b, c].sort());
    });
    const [w] = await get(`/api/workflow/${n("corr")}/correlated/${n("c1")}?includeTasks=true`);
    assert.equal(w.tasks.length, 1);
    const { json } = await ok("POST", `/api/workflow/${n("corr")}/correlated`, [n("c1"), n("c2")]);
    assert.deepEqual([ids(json[n("c1")]), ids(json[n("c2")])], [[a], [b]]);
  },
  "search understands query expressions": async () => {
    for (const w of ["find_a", "find_b"]) await register(w);
    const before = Date.now() - 60000;
    const [a, b] = [await start("find_a"), await start("find_b")];
    await ok("DELETE", `/api/workflow/${b}`);
    const search = async (query, path = "search") => (await get(`/api/workflow/${path}?freeText=*&query=${encodeURIComponent(query)}`)).results.map((w) => w.workflowId).sort();
    const both = `workflowType IN (${n("find_a")},${n("find_b")})`;
    await eventually(async () => {
      assert.deepEqual(await search(both), [a, b].sort());
      assert.deepEqual(await search(`${both} AND status = "TERMINATED"`), [b]);
      assert.deepEqual(await search(`${both} AND startTime > ${before} AND status IN (RUNNING)`), [a]);
      assert.deepEqual(await search(`${both} AND startTime < ${before}`), []);
      assert.deepEqual(await search(both, "search-v2"), [a, b].sort());
      const tasks = await get(`/api/tasks/search?freeText=*&query=${encodeURIComponent(`taskDefName = "${n("find_a_t")}"`)}`);
      assert.deepEqual(tasks.results.map((t) => t.workflowId), [a]);
      const full = await get(`/api/tasks/search-v2?freeText=*&query=${encodeURIComponent(`taskDefName = "${n("find_a_t")}"`)}`);
      assert.deepEqual(full.results.map((t) => t.workflowInstanceId), [a]);
    });
  },
  "update-v2 returns the worker's next task": async () => {
    await register("next");
    await start("next");
    await start("next");
    const first = await poll("next_t");
    assert.equal(first.workerId, "w1");
    const done = { taskId: first.taskId, workflowInstanceId: first.workflowInstanceId, workerId: "w1", status: "COMPLETED", outputData: {} };
    const second = await ok("POST", "/api/tasks/update-v2", done);
    assert.equal(second.status, 200);
    assert.notEqual(second.json.taskId, first.taskId);
    assert.equal(second.json.taskDefName, n("next_t"));
    const last = await ok("POST", "/api/tasks/update-v2", { ...done, taskId: second.json.taskId, workflowInstanceId: second.json.workflowInstanceId });
    assert.equal(last.status, 204);
  },
  "a log line is the request body": async () => {
    await register("log");
    await start("log");
    const { taskId } = await poll("log_t");
    await ok("POST", `/api/tasks/${taskId}/log`, "one line");
    await eventually(async () => assert.deepEqual((await get(`/api/tasks/${taskId}/log`)).map((l) => l.log), ["one line"]));
  },
  "queue sizes can be asked for by task type": async () => {
    await register("size");
    await start("size");
    await start("size");
    await eventually(async () => {
      assert.equal(await get(`/api/tasks/queue/size?taskType=${n("size_t")}`), 2);
      assert.deepEqual(await get(`/api/tasks/queue/sizes?taskType=${n("size_t")}&taskType=${n("size_u")}`), { [n("size_t")]: 2, [n("size_u")]: 0 });
    });
  },
  "tasks of a workflow are paged and filtered": async () => {
    await register("tasks");
    const id = await start("tasks");
    await ok("POST", `/api/tasks/${id}/t/COMPLETED`, {});
    await eventually(async () => assert.equal((await get(`/api/workflow/${id}/tasks`)).totalHits, 2));
    const page = await get(`/api/workflow/${id}/tasks?start=1&count=1`);
    assert.deepEqual([page.totalHits, page.results.map((t) => t.referenceTaskName)], [2, ["u"]]);
    const completed = await get(`/api/workflow/${id}/tasks?status=COMPLETED`);
    assert.deepEqual(completed.results.map((t) => t.referenceTaskName), ["t"]);
    assert.deepEqual((await get(`/api/workflow/${id}?includeTasks=false`)).tasks ?? [], []);
  },
  "workflows are terminated, removed and searched in bulk": async () => {
    await register("bulk");
    const ids = [await start("bulk"), await start("bulk"), await start("bulk")];
    const found = (await ok("POST", "/api/workflow/bulk/search?includeTasks=false", [ids[0], "missing"])).json;
    assert.deepEqual([found.bulkSuccessfulResults.map((w) => w.workflowId), Object.keys(found.bulkErrorResults)], [[ids[0]], ["missing"]]);
    await ok("POST", "/api/workflow/bulk/terminate?reason=why", [ids[0]]);
    const ended = await get(`/api/workflow/${ids[0]}`);
    assert.deepEqual([ended.status, ended.reasonForIncompletion], ["TERMINATED", "why"]);
    await ok("DELETE", "/api/workflow/bulk/remove?archiveWorkflow=false", [ids[0]]);
    await ok("DELETE", "/api/workflow/bulk/terminate-remove?archiveWorkflow=false", [ids[1]]);
    await ok("DELETE", `/api/workflow/${ids[2]}/terminate-remove?archiveWorkflow=false`);
    for (const id of ids) assert.equal((await call("GET", `/api/workflow/${id}`)).status, 404);
  },
  "running workflows are filtered by start time in milliseconds": async () => {
    await register("run");
    const id = await start("run");
    const now = Date.now();
    const running = (from, to) => get(`/api/workflow/running/${n("run")}?version=1&startTime=${from}&endTime=${to}`);
    await eventually(async () => assert.deepEqual(await running(now - 60000, now + 60000), [id]));
    assert.deepEqual(await running(now - 120000, now - 60000), []);
  },
  "decide and requeue answer": async () => {
    await register("misc");
    const id = await start("misc");
    await ok("PUT", `/api/workflow/decide/${id}`);
    assert.match((await ok("POST", `/api/tasks/queue/requeue/${n("misc_t")}`)).type, /text\/plain/);
  },
};

const results = await Promise.allSettled(Object.values(checks).map((fn) => fn()));
Object.keys(checks).forEach((name, i) => {
  const failed = results[i].status === "rejected";
  console.log(failed ? "FAIL" : "ok  ", name);
  if (failed) console.log("     ", results[i].reason.message.slice(0, 600));
});
process.exitCode = results.some((r) => r.status === "rejected") ? 1 : 0;
