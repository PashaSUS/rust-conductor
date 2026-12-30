// Live check of the agents (/api/agent). Every expectation also holds for Conductor OSS.
//   node tests/agents_live.mjs http://localhost:18091 [port]
// The script stands in for the model and for a web service, on `port` (61750). Start the
// server with OPENAI_API_KEY=test and OPENAI_BASE_URL=http://localhost:61750.
// Use a throwaway database. Takes about 10 seconds.
import assert from "node:assert/strict";
import { createServer } from "node:http";

const url = process.argv[2];
const port = Number(process.argv[3] ?? 61750);
const run = Date.now().toString(36);
const n = (name) => `${name}_${run}`;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ── The model: "use <tool>" asks for a tool, "say:<text>:end" gives that text. ──
const asked = [];
const answer = (body) => {
  const said = body.input.filter((i) => i.type === "message" && i.role === "user");
  const text = said.map((i) => (typeof i.content === "string" ? i.content : i.content.map((c) => c.text ?? "").join(" "))).join(" ");
  const tools = (body.tools ?? []).map((t) => t.name);
  const answered = text.includes("[TOOL RESULTS]") || body.input.some((i) => i.type === "function_call_output");
  if (JSON.stringify(body).includes("Based on the conversation so far")) return [[], text.includes("]: ") ? "DONE" : n("writer")];
  const wanted = [...text.matchAll(/use (\w+)/g)].map((m) => m[1]).filter((name) => tools.includes(name));
  if (wanted.length && !answered) return [wanted, ""];
  return [[], text.match(/say:(.*?):end/s)?.[1] ?? (answered ? "after the tools" : `answer to ${text.slice(0, 20)}`)];
};
const model = createServer(async (req, res) => {
  let raw = "";
  for await (const part of req) raw += part;
  const send = (body) => res.setHeader("content-type", "application/json").end(JSON.stringify(body));
  if (!req.url.endsWith("/responses")) return send({ ok: true });
  const body = JSON.parse(raw);
  asked.push(body);
  const [calls, text] = answer(body);
  const output = calls.length
    ? calls.map((name, i) => ({ type: "function_call", id: `f${i}`, call_id: `c${i}`, name, arguments: '{"path":"p"}' }))
    : [{ type: "message", role: "assistant", content: [{ type: "output_text", text }] }];
  send({ id: "r", object: "response", model: body.model, status: "completed", output, usage: { input_tokens: 10, output_tokens: 5, total_tokens: 15 } });
});
await new Promise((ready) => model.listen(port, "0.0.0.0", ready));

const call = async (method, path, body) => {
  const res = await fetch(url + path, { method, headers: { "content-type": "application/json" }, body: body && JSON.stringify(body) });
  const text = await res.text();
  let parsed = text;
  try { parsed = JSON.parse(text); } catch { /* plain text */ }
  return { status: res.status, body: parsed };
};
const ok = async (...args) => {
  const res = await call(...args);
  assert.ok(res.status < 300, `${args[0]} ${args[1]}: ${res.status} ${JSON.stringify(res.body)}`);
  return res.body;
};
const agent = (name, more) => ({ name: n(name), model: "openai/gpt-4o", instructions: `Be ${name}`, ...more });
const schema = { type: "object", properties: { path: { type: "string" } }, required: ["path"] };
const tool = (name, toolType = "worker", more) => ({ name: n(name), toolType, description: name, inputSchema: schema, ...more });
const start = async (agentConfig, prompt = "hello", more) =>
  (await ok("POST", "/api/agent/start", { agentConfig, prompt, ...more })).executionId;
const until = async (id, test) => {
  let state;
  for (const end = Date.now() + 25000; Date.now() < end; await sleep(100)) {
    state = await ok("GET", `/api/agent/${id}/status`);
    if (test(state)) return state;
  }
  throw new Error(`still ${JSON.stringify(state)}`);
};
const ends = (id, status = "COMPLETED") => until(id, (s) => !["RUNNING", "PAUSED"].includes(s.status)).then((s) => {
  assert.equal(s.status, status, JSON.stringify(s));
  return s;
});
const work = async (name, times, outputData = { result: `${name} done` }) => {
  for (const end = Date.now() + 25000; times > 0 && Date.now() < end; ) {
    const t = (await call("GET", `/api/tasks/poll/${n(name)}?workerid=w`)).body;
    if (!t?.taskId) continue;
    await ok("POST", "/api/tasks", { taskId: t.taskId, workflowInstanceId: t.workflowInstanceId, status: "COMPLETED", outputData });
    times--;
  }
  assert.equal(times, 0, `nothing to poll for ${name}`);
};
/** The events of a run, up to its end. */
const events = async (id, last) => {
  const stop = new AbortController();
  const timer = setTimeout(() => stop.abort(), 20000);
  const headers = last ? { "last-event-id": String(last) } : {};
  const res = await fetch(`${url}/api/agent/stream/${id}`, { headers, signal: stop.signal });
  let text = "";
  for await (const part of res.body.pipeThrough(new TextDecoderStream())) {
    text += part;
    if (/^event: ?(done|error)$/m.test(text) && text.endsWith("\n\n")) break;
  }
  clearTimeout(timer);
  return text.split("\n\n").filter((e) => e.includes("data:")).map((e) => JSON.parse(e.match(/^data: ?(.*)$/m)[1]));
};
const types = (list) => list.map((e) => e.type);

const checks = {
  "an agent is deployed, listed, described and deleted": async () => {
    const deployed = await ok("POST", "/api/agent/deploy", { agentConfig: agent("kept", { tools: [tool("look")] }) });
    assert.equal(deployed.agentName, n("kept"));
    assert.deepEqual(deployed.requiredWorkers, [n("look")]);
    const listed = (await ok("GET", "/api/agent/list")).find((a) => a.name === n("kept"));
    assert.equal(listed.version, 1);
    assert.equal((await ok("GET", `/api/agent/${n("kept")}`)).instructions, "Be kept");
    const id = (await ok("POST", "/api/agent/start", { name: n("kept"), prompt: "hello" })).executionId;
    await ends(id);
    const found = await ok("GET", `/api/agent/executions?agentName=${n("kept")}`);
    assert.equal(found.totalHits, 1);
    await ok("DELETE", `/api/agent/${n("kept")}`);
    assert.equal((await call("GET", `/api/agent/${n("kept")}`)).status, 404);
  },
  "an answer comes with its events and tokens": async () => {
    const id = await start(agent("plain"));
    const list = await events(id);
    assert.deepEqual(types(list), ["thinking", "done"]);
    assert.deepEqual(list.map((e) => e.id), [1, 2]);
    assert.equal((await ends(id)).output.result, "answer to hello");
    assert.equal((await ok("GET", `/api/agent/execution/${id}`)).tokenUsage.totalTokens, 15);
    assert.deepEqual(types(await events(id, 1)), ["done"]);
    await ok("POST", `/api/agent/executions/${id}/restart`);
    assert.equal((await ends(id)).output.result, "answer to hello");
  },
  "workers run the tools that the model asks for": async () => {
    const id = await start(agent("tools", { tools: [tool("one"), tool("two")] }), `use ${n("one")} use ${n("two")}`);
    const [list] = await Promise.all([events(id), work("one", 1), work("two", 1)]);
    assert.equal(list.filter((e) => e.type === "tool_result").length, 2);
    assert.equal((await ends(id)).output.result, "after the tools");
  },
  "a tool can wait for approval": async () => {
    const hook = tool("hook", "http", { approvalRequired: true, config: { url: `${process.env.MOCK ?? `http://localhost:${port}`}/hook`, method: "POST" } });
    for (const [approved, result] of [[true, "after the tools"], [false, undefined]]) {
      const id = await start(agent(`approval_${approved}`, { tools: [hook] }), `use ${n("hook")}`);
      const waiting = await until(id, (s) => s.isWaiting);
      assert.ok(waiting.pendingTool);
      await ok("POST", `/api/agent/${id}/respond`, { approved, reason: "because" });
      assert.equal((await ends(id)).output.result, result);
    }
  },
  "a guardrail stops an answer": async () => {
    const guard = { name: "g", guardrailType: "regex", patterns: ["answer"], mode: "block", onFail: "raise", position: "output", message: "no" };
    await ends(await start(agent("guarded", { guardrails: [guard] })), "FAILED");
  },
  "teams hand over, run one after another, and side by side": async () => {
    const team = [agent("writer"), agent("editor")];
    for (const strategy of ["handoff", "sequential", "parallel"]) {
      const id = await start(agent(strategy, { strategy, agents: team }));
      const list = await events(id);
      assert.ok(list.some((e) => e.type === "handoff" && e.target === n("writer")), strategy);
      const inside = list.filter((e) => e.type === "thinking" && e.executionId !== id);
      assert.ok(inside.length > 0, `${strategy}: events of the team`);
      await ends(id);
    }
  },
  "a plan becomes a workflow of its own": async () => {
    const plan = { steps: [
      { id: "a", operations: [{ tool: n("step"), args: { path: "x" } }] },
      { id: "b", depends_on: ["a"], operations: [{ tool: n("step"), args: { path: { $ref: "a" } } }] },
    ] };
    const config = agent("planned", { strategy: "plan_execute", tools: [tool("step")], planner: agent("planner") });
    const id = await start(config, `say:\`\`\`json\n${JSON.stringify(plan)}\n\`\`\`:end`);
    await Promise.all([work("step", 2), ends(id)]);
  },
  "a run is told something, paused, resumed and cancelled": async () => {
    const id = await start(agent("steered", { tools: [tool("slow")] }), `use ${n("slow")}`);
    await until(id, () => asked.some((b) => b.instructions?.includes("Be steered")));
    await ok("POST", `/api/agent/${id}/signal`, { message: "hurry" });
    await ok("PUT", `/api/agent/${id}/pause`);
    assert.equal((await ok("GET", `/api/agent/${id}/status`)).status, "PAUSED");
    await ok("PUT", `/api/agent/${id}/resume`);
    assert.equal((await ok("GET", `/api/agent/${id}/status`)).status, "RUNNING");
    await ok("DELETE", `/api/agent/${id}/cancel`);
    await ends(id, "TERMINATED");
  },
  "a run outside the engine is recorded": async () => {
    const { executionId } = await ok("POST", "/api/agent/execution", { workflowName: n("outside"), input: { prompt: "p" } });
    await ok("POST", `/api/agent/events/${executionId}`, { type: "thinking", content: "hm" });
    await ok("POST", `/api/agent/execution/${executionId}/complete`, { result: "fine" });
    await ends(executionId);
  },
  "unknown agents and runs are not found": async () => {
    for (const path of ["/api/agent/nope", "/api/agent/nope/status", "/api/agent/stream/nope"]) {
      assert.equal((await call("GET", path)).status, 404, path);
    }
    const providers = (await ok("GET", "/api/providers/status")).providers;
    assert.equal(providers.find((p) => p.name === "openai").configured, true);
  },
};

let failed = 0;
await Promise.all(Object.entries(checks).map(async ([name, check]) => {
  try {
    await check();
    console.log(`ok   ${name}`);
  } catch (e) {
    failed++;
    console.log(`FAIL ${name}\n     ${e.stack}`);
  }
}));
model.close();
model.closeAllConnections();
process.exitCode = failed ? 1 : 0;
