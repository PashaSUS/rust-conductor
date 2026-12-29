import type { WorkflowDef, WorkflowTask } from "@/api/conductor";
import type { DesignerTask } from "./types";

/* Conversion between saved definitions and the designer's tasks.
 *
 * The designer shows only some fields and no nested tasks. An imported task
 * therefore keeps its original in `source`, and saving writes the shown fields
 * over it, so everything else survives. */

const isSwitch = (type?: string) => type === "SWITCH" || type === "DECISION";

/** Fields that mean something only for the task's own type. */
const TYPE_FIELDS = [
  "forkTasks", "joinOn", "decisionCases", "defaultCase", "caseExpression", "caseValueParam",
  "expression", "evaluatorType", "loopCondition", "loopOver",
] as const satisfies (keyof WorkflowTask)[];

/** Every task inside this one: fork branches, cases, loop bodies, at any depth. */
export function nestedTasks(wt: WorkflowTask): WorkflowTask[] {
  const children = [
    ...(wt.forkTasks ?? []).flat(),
    ...Object.values(wt.decisionCases ?? {}).flat(),
    ...(wt.defaultCase ?? []),
    ...(wt.loopOver ?? []),
    ...(wt.mapTask ? [wt.mapTask] : []),
  ];
  return children.flatMap((c) => [c, ...nestedTasks(c)]);
}

export function fromWorkflowTask(wt: WorkflowTask, id: string, outputKeys: string[]): DesignerTask {
  return {
    id, name: wt.name, taskReferenceName: wt.taskReferenceName,
    type: wt.type || "SIMPLE", description: wt.description || "",
    inputParameters: wt.inputParameters || {},
    inputParameterDefinitions: wt.inputParameterDefinitions,
    outputKeys, subWorkflowParam: wt.subWorkflowParam,
    optional: wt.optional, caseExpression: wt.caseExpression ?? wt.expression,
    caseValueParam: wt.caseValueParam,
    caseNames: wt.decisionCases ? Object.keys(wt.decisionCases) : undefined,
    loopCondition: wt.loopCondition,
    source: wt,
  };
}

export function toWorkflowTask(t: DesignerTask): WorkflowTask {
  const src = t.source;
  const wt: WorkflowTask = {
    ...src, name: t.name, taskReferenceName: t.taskReferenceName, type: t.type, inputParameters: t.inputParameters,
  };
  const sameType = !src || (src.type || "SIMPLE") === t.type || (isSwitch(src.type) && isSwitch(t.type));
  if (!sameType) for (const field of TYPE_FIELDS) delete wt[field];

  if (t.description !== (src?.description ?? "")) wt.description = t.description;
  if (t.optional !== src?.optional) wt.optional = t.optional;
  if (t.inputParameterDefinitions !== src?.inputParameterDefinitions) {
    wt.inputParameterDefinitions = t.inputParameterDefinitions?.length ? t.inputParameterDefinitions : undefined;
  }
  if (t.subWorkflowParam) wt.subWorkflowParam = t.subWorkflowParam;

  if (t.type === "DYNAMIC_FORK_JOIN") {
    const param = t.inputParameters.dynamicForkJoinTasksParam as string | undefined;
    if (param || !src) wt.dynamicForkJoinTasksParam = param || "dynamicTasks";
  }
  if (isSwitch(t.type)) {
    if (t.caseExpression !== (src?.caseExpression ?? src?.expression)) {
      const field = src?.caseExpression == null && src?.expression != null ? "expression" : "caseExpression";
      wt[field] = t.caseExpression;
    }
    if (t.caseValueParam !== src?.caseValueParam) wt.caseValueParam = t.caseValueParam;
    if (t.caseNames) {
      wt.decisionCases = Object.fromEntries(t.caseNames.map((n) => [n, src?.decisionCases?.[n] ?? []]));
    }
  }
  if (t.type === "DO_WHILE" && t.loopCondition !== src?.loopCondition) wt.loopCondition = t.loopCondition;
  return wt;
}

/** How many nested tasks will be saved with this one. */
export const nestedCount = (t: DesignerTask) => (t.source ? nestedTasks(toWorkflowTask(t)).length : 0);

/** The original without its nested tasks: their reference names must stay unique. */
export function withoutNestedTasks(src: WorkflowTask): WorkflowTask {
  const { forkTasks: _f, decisionCases: _c, defaultCase: _d, loopOver: _l, mapTask: _m, ...rest } = src;
  return rest;
}

export function toWorkflowDef(
  src: WorkflowDef | null,
  shown: { name: string; version: number; description: string; tasks: WorkflowTask[]; inputKeys: string[]; outputs: Record<string, unknown> },
): WorkflowDef {
  const def: WorkflowDef = { ...src, name: shown.name, version: shown.version, tasks: shown.tasks };
  if (!src || shown.description !== (src.description ?? "")) def.description = shown.description;
  if (src?.inputParameters || shown.inputKeys.length > 0) def.inputParameters = shown.inputKeys;
  if (src?.outputParameters || Object.keys(shown.outputs).length > 0) def.outputParameters = shown.outputs;
  return def;
}
