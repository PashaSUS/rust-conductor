// Live check of SWITCH, INLINE and DO_WHILE. Every expectation also holds for
// Conductor OSS, so it can run against either server.
//   node tests/system_tasks_live.mjs http://localhost:18091
// Use a throwaway database. Takes about 10 seconds.
import assert from "node:assert/strict";

const url = process.argv[2];
const run = Date.now().toString(36);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const http = async (method, path, body) => {
  const res = await fetch(url + path, { method, headers: { "content-type": "application/json" }, body: body && JSON.stringify(body) });
  const text = await res.text();
  assert.ok(res.status < 300, `${method} ${path}: ${res.status} ${text}`);
  try { return text ? JSON.parse(text) : null; } catch { return text; }
};
const n = (name) => `${name}_${run}`;
const worker = (ref, more) => ({ name: n(ref), taskReferenceName: ref, type: "SIMPLE", ...more });
const system = (type, ref, inputParameters = {}, more = {}) => ({ name: ref, taskReferenceName: ref, type, inputParameters, ...more });
const js = (ref, expression, input = {}, more) => system("INLINE", ref, { evaluatorType: "graaljs", expression, ...input }, more);
const define = async (name, tasks, more = {}) => {
  const walk = (ts) => ts.flatMap((t) => [t, ...walk([...(t.loopOver ?? []), ...(t.forkTasks ?? []).flat(), ...Object.values(t.decisionCases ?? {}).flat(), ...(t.defaultCase ?? [])])]);
  const defs = walk(tasks).filter((t) => t.type === "SIMPLE").map((t) => ({ name: t.name, retryCount: 0, ownerEmail: "test@example.com" }));
  if (defs.length) await http("POST", "/api/metadata/taskdefs", defs);
  await http("POST", "/api/metadata/workflow", { name: n(name), version: 1, schemaVersion: 2, ownerEmail: "test@example.com", timeoutSeconds: 0, tasks, ...more });
};
let started = 0;
const start = async (label, tasks, input = {}, more) => {
  const name = `${label}${++started}`;
  await define(name, tasks, more);
  return http("POST", "/api/workflow", { name: n(name), version: 1, input });
};
const until = async (id, status = "COMPLETED", ms = 40000) => {
  let wf;
  for (const end = Date.now() + ms; Date.now() < end; await sleep(100)) {
    wf = await http("GET", `/api/workflow/${id}`);
    if (wf.status !== "RUNNING") break;
  }
  assert.equal(wf.status, status, `${wf.reasonForIncompletion} ${JSON.stringify(wf.tasks.map((t) => [t.referenceTaskName, t.status]))}`);
  return wf;
};
const out = (wf, ref) => wf.tasks.find((t) => t.referenceTaskName === ref)?.outputData;
const refs = (wf) => wf.tasks.map((t) => t.referenceTaskName);
const work = async (ref, outputData = {}) => {
  for (const end = Date.now() + 40000; Date.now() < end; ) {
    const t = await http("GET", `/api/tasks/poll/${n(ref)}?workerid=w`);
    if (!t) continue;
    await http("POST", "/api/tasks", { taskId: t.taskId, workflowInstanceId: t.workflowInstanceId, status: "COMPLETED", outputData });
    return t;
  }
  throw new Error(`nothing to poll for ${ref}`);
};
const pick = (evaluatorType, expression, input) =>
  system("SWITCH", "sw", input, { evaluatorType, expression, decisionCases: { a: [js("hit_a", "'a'")], 2: [js("hit_2", "'2'")] }, defaultCase: [js("other", "'other'")] });
const loop = (ref, loopCondition, loopOver, input = {}) => system("DO_WHILE", ref, input, { loopCondition, loopOver });

const checks = {
  "SWITCH value-param picks the case, or the default": async () => {
    for (const [v, want] of [["a", "hit_a"], [2, "hit_2"], ["zzz", "other"]]) {
      const wf = await until(await start("sw_param", [pick("value-param", "v", { v: "${workflow.input.v}" })], { v }));
      assert.deepEqual(refs(wf), ["sw", want]);
      assert.deepEqual([out(wf, "sw").selectedCase, out(wf, "sw").evaluationResult], [`${v}`, [`${v}`]]);
    }
  },
  "SWITCH evaluates JavaScript on its resolved input": async () => {
    const tasks = [js("first", "({ k: 'A' })"), pick("javascript", "$.k.toLowerCase()", { k: "${first.output.result.k}" }), js("after", "1")];
    assert.deepEqual(refs(await until(await start("sw_js", tasks))), ["first", "sw", "hit_a", "after"]);
  },
  "SWITCH continues after a branch with workers, and without a matching branch": async () => {
    const sw = system("SWITCH", "sw", { v: "${workflow.input.v}" }, { evaluatorType: "value-param", expression: "v", decisionCases: { yes: [worker("swork"), js("swend", "$.x", { x: "${swork.output.x}" })] } });
    const tasks = [sw, js("after", "'end'")];
    const id = await start("sw_work", tasks, { v: "yes" });
    await work("swork", { x: 7 });
    const wf = await until(id);
    assert.equal(out(wf, "swend").result, 7);
    assert.equal(out(wf, "after").result, "end");
    assert.deepEqual(refs(await until(await start("sw_none", tasks, { v: "no" }))), ["sw", "after"]);
  },
  "INLINE returns what the script evaluates to": async () => {
    const tasks = [js("num", "(function(){ return $.a * 2 + 2; })()", { a: "${workflow.input.a}" }),
      js("obj", "function f(){ return { list: [$.n, 'x'], ok: true }; } f();", { n: "${num.output.result}" })];
    const wf = await until(await start("inline", tasks, { a: 20 }, { outputParameters: { r: "${obj.output.result}" } }));
    assert.equal(out(wf, "num").result, 42);
    assert.deepEqual(wf.output, { r: { list: [42, "x"], ok: true } });
  },
  "INLINE that fails, fails the workflow unless it is optional": async () => {
    const wf = await until(await start("inline_bad", [js("bad", "$.a.b.c")]), "FAILED");
    assert.deepEqual(refs(wf), ["bad"]);
    const tasks = [js("bad", "throw new Error('boom')", {}, { optional: true }), js("after", "1")];
    const ok = await until(await start("inline_opt", tasks));
    assert.match(ok.tasks[0].reasonForIncompletion, /boom/);
    assert.equal(ok.tasks[0].status, "COMPLETED_WITH_ERRORS");
  },
  "a script that never ends is stopped": async () => {
    const wf = await until(await start("inline_spin", [js("spin", "while (true) {}")]), "FAILED");
    assert.match(wf.tasks[0].reasonForIncompletion, /4 seconds/);
  },
  "DO_WHILE of system tasks counts iterations": async () => {
    const tasks = [loop("lp", "if ($.lp['iteration'] < $.max) { true; } else { false; }", [js("body", "$.i * 10", { i: "${lp.output.iteration}" })], { max: "${workflow.input.max}" }), js("after", "$.x", { x: "${lp.output.iteration}" })];
    const wf = await until(await start("lp_sys", tasks, { max: 3 }));
    assert.deepEqual(refs(wf), ["lp", "body__1", "body__2", "body__3", "after"]);
    assert.deepEqual(out(wf, "lp"), { iteration: 3, 1: { body: { result: 10 } }, 2: { body: { result: 20 } }, 3: { body: { result: 30 } } });
    assert.equal(out(wf, "after").result, 3);
    assert.deepEqual(refs(await until(await start("lp_once", tasks, { max: 0 }))), ["lp", "body__1", "after"]);
  },
  "DO_WHILE of workers passes outputs on and tests them": async () => {
    const tasks = [loop("lp", "$.lw2.more == true", [worker("lw1", { inputParameters: { i: "${lp.output.iteration}" } }), worker("lw2", { inputParameters: { got: "${lw1.output.v}" } })])];
    const id = await start("lp_work", tasks);
    for (const i of [1, 2, 3]) {
      const first = await work("lw1", { v: `v${i}` });
      assert.deepEqual([first.referenceTaskName, first.inputData.i], [`lw1__${i}`, i]);
      const second = await work("lw2", { more: i < 3 });
      assert.deepEqual([second.referenceTaskName, second.inputData.got], [`lw2__${i}`, `v${i}`]);
    }
    assert.equal(out(await until(id), "lp").iteration, 3);
  },
  "DO_WHILE body can branch and fork": async () => {
    const sw = system("SWITCH", "sw", { i: "${lp.output.iteration}" }, { evaluatorType: "javascript", expression: "$.i % 2 ? 'odd' : 'even'", decisionCases: { odd: [js("odd", "1")], even: [js("even", "1")] } });
    const body = [sw, system("FORK_JOIN", "fk", {}, { forkTasks: [[js("f1", "1")], [js("f2", "2")]] }), system("JOIN", "jn", {}, { joinOn: ["f1", "f2"] })];
    const wf = await until(await start("lp_nest", [loop("lp", "$.lp.iteration < 2", body)]));
    assert.deepEqual(refs(wf).sort(), ["lp", "sw__1", "odd__1", "fk__1", "f1__1", "f2__1", "jn__1", "sw__2", "even__2", "fk__2", "f1__2", "f2__2", "jn__2"].sort());
  },
  "a loop in one fork branch does not wait for another branch": async () => {
    const tasks = [system("FORK_JOIN", "fk", {}, { forkTasks: [[worker("slow")], [loop("lp", "$.lp.iteration < 3", [js("body", "1")]), worker("next")]] }), system("JOIN", "jn", {}, { joinOn: ["slow", "next"] })];
    const id = await start("lp_fork", tasks);
    await work("next");
    await work("slow");
    await until(id);
  },
  "DO_WHILE with a condition that cannot be evaluated fails": async () => {
    const wf = await until(await start("lp_bad", [loop("lp", "$.nope.x < 1", [js("body", "1")])]), "FAILED");
    assert.match(wf.tasks.find((t) => t.referenceTaskName === "lp").reasonForIncompletion, /Unable to evaluate condition/);
  },
  "a child workflow of system tasks returns its output": async () => {
    await define("child", [js("c", "5")], { outputParameters: { v: "${c.output.result}" } });
    const sub = system("SUB_WORKFLOW", "sub", {}, { subWorkflowParam: { name: n("child"), version: 1 } });
    const wf = await until(await start("parent", [sub, js("after", "$.v + 1", { v: "${sub.output.v}" })]));
    assert.equal(out(wf, "after").result, 6);
  },
  "a loop can run more than 100 times": async () => {
    const wf = await until(await start("lp_long", [loop("lp", "$.lp.iteration < 120", [js("body", "1")])]));
    assert.equal(out(wf, "lp").iteration, 120);
  },
};

const results = await Promise.allSettled(Object.values(checks).map((fn) => fn()));
Object.keys(checks).forEach((name, i) => {
  const failed = results[i].status === "rejected";
  console.log(failed ? "FAIL" : "ok  ", name);
  if (failed) console.log("     ", results[i].reason.message.slice(0, 700));
});
process.exitCode = results.some((r) => r.status === "rejected") ? 1 : 0;
