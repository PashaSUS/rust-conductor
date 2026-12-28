import {
  type Node,
  type Edge,
  Position,
  MarkerType,
  Handle,
} from "@xyflow/react";
import type { WorkflowTask, TaskResult } from "@/api/conductor";
import { useThemeText, type ThemeText } from "@/components/ThemeContext";

// ── Status colors ──

export const STATUS_COLORS: Record<string, { bg: string; border: string; text: string }> = {
  COMPLETED:   { bg: "#ecfdf5", border: "#10b981", text: "#065f46" },
  IN_PROGRESS: { bg: "#eff6ff", border: "#3b82f6", text: "#1e40af" },
  SCHEDULED:   { bg: "#fffbeb", border: "#f59e0b", text: "#92400e" },
  FAILED:      { bg: "#fef2f2", border: "#ef4444", text: "#991b1b" },
  FAILED_WITH_TERMINAL_ERROR: { bg: "#fef2f2", border: "#dc2626", text: "#7f1d1d" },
  TIMED_OUT:   { bg: "#fef2f2", border: "#f97316", text: "#9a3412" },
  CANCELED:    { bg: "#f5f5f5", border: "#737373", text: "#404040" },
  SKIPPED:     { bg: "#f5f5f5", border: "#a3a3a3", text: "#525252" },
};

export const DEFAULT_COLOR = { bg: "#f9fafb", border: "#d1d5db", text: "#374151" };

// ── Task type icons ──

function taskTypeLabel(type: string | undefined, t: ThemeText): string {
  switch (type?.toUpperCase()) {
    case "FORK_JOIN": return t.diagramFork;
    case "JOIN":      return t.diagramJoin;
    case "DECISION":
    case "SWITCH":    return t.diagramSwitch;
    case "SUB_WORKFLOW": return t.diagramSubWf;
    case "DO_WHILE":  return t.diagramLoop;
    case "EVENT":     return t.diagramEvent;
    case "HTTP":      return t.diagramHttp;
    case "WAIT":      return t.diagramWait;
    case "TERMINATE": return t.diagramEnd;
    default:          return t.diagramTask;
  }
}

// ── Custom node ──

export function TaskNode({ data }: { data: { label: string; taskType: string; status?: string; refName: string } }) {
  const t = useThemeText();
  const colors = data.status ? (STATUS_COLORS[data.status] ?? DEFAULT_COLOR) : DEFAULT_COLOR;

  return (
    <div
      style={{
        background: colors.bg,
        border: `2px solid ${colors.border}`,
        borderRadius: 8,
        padding: "8px 14px",
        minWidth: 160,
        fontFamily: "system-ui, sans-serif",
        boxShadow: "0 1px 3px rgba(0,0,0,0.1)",
        cursor: data.refName ? "pointer" : "default",
      }}
    >
      <Handle type="target" position={Position.Top} style={{ background: colors.border }} />
      <div style={{ fontSize: 10, color: "#6b7280", marginBottom: 2 }}>
        {taskTypeLabel(data.taskType, t)}
      </div>
      <div style={{ fontSize: 13, fontWeight: 600, color: colors.text }}>
        {data.label}
      </div>
      <div style={{ fontSize: 10, color: "#9ca3af", marginTop: 1 }}>{data.refName}</div>
      {data.status && (
        <div
          style={{
            fontSize: 9,
            fontWeight: 700,
            color: colors.text,
            background: colors.border + "22",
            borderRadius: 4,
            padding: "1px 6px",
            marginTop: 4,
            display: "inline-block",
          }}
        >
          {data.status}
        </div>
      )}
      <Handle type="source" position={Position.Bottom} style={{ background: colors.border }} />
    </div>
  );
}

export const nodeTypes = { task: TaskNode };

// ── Graph layout constants ──

const X_SPACING = 220;
const Y_SPACING = 100;

// ── Convert workflow tasks → nodes & edges ──

interface LayoutResult {
  nodes: Node[];
  edges: Edge[];
}

export function buildGraph(
  definitionTasks: WorkflowTask[],
  runtimeTasks: TaskResult[],
  t: ThemeText,
): LayoutResult {
  const nodes: Node[] = [];
  const edges: Edge[] = [];

  const statusMap = new Map<string, string>();
  for (const rt of runtimeTasks) {
    statusMap.set(rt.referenceTaskName, rt.status);
  }

  let nodeIdCounter = 0;
  const nextId = () => `n${nodeIdCounter++}`;

  const startId = nextId();
  nodes.push({
    id: startId,
    type: "task",
    position: { x: 0, y: 0 },
    data: { label: t.diagramStart, taskType: "START", refName: "", status: undefined },
  });

  function layoutTasks(
    tasks: WorkflowTask[],
    parentIds: string[],
    startX: number,
    startY: number,
  ): { terminalIds: string[]; maxX: number; maxY: number } {
    let currentIds = parentIds;
    let y = startY;
    let maxX = startX;

    for (const task of tasks) {
      const type = (task.type ?? "SIMPLE").toUpperCase();

      if (type === "FORK_JOIN" && task.forkTasks?.length) {
        const forkId = nextId();
        nodes.push({
          id: forkId,
          type: "task",
          position: { x: startX, y },
          data: {
            label: task.name,
            taskType: type,
            refName: task.taskReferenceName,
            status: statusMap.get(task.taskReferenceName),
          },
        });
        for (const pid of currentIds) {
          edges.push({
            id: `e-${pid}-${forkId}`,
            source: pid,
            target: forkId,
            markerEnd: { type: MarkerType.ArrowClosed },
            style: { stroke: "#94a3b8" },
          });
        }

        const branchTerminals: string[] = [];
        let branchX = startX - ((task.forkTasks.length - 1) * X_SPACING) / 2;
        let branchMaxY = y + Y_SPACING;

        for (const branch of task.forkTasks) {
          const result = layoutTasks(branch, [forkId], branchX, y + Y_SPACING);
          branchTerminals.push(...result.terminalIds);
          branchMaxY = Math.max(branchMaxY, result.maxY);
          maxX = Math.max(maxX, result.maxX);
          branchX += X_SPACING;
        }

        currentIds = branchTerminals;
        y = branchMaxY + Y_SPACING;
      } else if ((type === "DECISION" || type === "SWITCH") && task.decisionCases) {
        const decId = nextId();
        nodes.push({
          id: decId,
          type: "task",
          position: { x: startX, y },
          data: {
            label: task.name,
            taskType: type,
            refName: task.taskReferenceName,
            status: statusMap.get(task.taskReferenceName),
          },
        });
        for (const pid of currentIds) {
          edges.push({
            id: `e-${pid}-${decId}`,
            source: pid,
            target: decId,
            markerEnd: { type: MarkerType.ArrowClosed },
            style: { stroke: "#94a3b8" },
          });
        }

        const cases = Object.entries(task.decisionCases);
        if (task.defaultCase?.length) {
          cases.push(["default", task.defaultCase]);
        }

        const branchTerminals: string[] = [];
        let branchX = startX - ((cases.length - 1) * X_SPACING) / 2;
        let branchMaxY = y + Y_SPACING;

        for (const [caseName, caseTasks] of cases) {
          const firstEdge = edges.length;
          const result = layoutTasks(caseTasks, [decId], branchX, y + Y_SPACING);
          if (caseTasks.length) edges[firstEdge].label = caseName;
          branchTerminals.push(...result.terminalIds);
          branchMaxY = Math.max(branchMaxY, result.maxY);
          maxX = Math.max(maxX, result.maxX);
          branchX += X_SPACING;
        }

        currentIds = branchTerminals;
        y = branchMaxY + Y_SPACING;
      } else if (type === "DO_WHILE" && task.loopOver?.length) {
        const loopId = nextId();
        nodes.push({
          id: loopId,
          type: "task",
          position: { x: startX, y },
          data: {
            label: task.name,
            taskType: type,
            refName: task.taskReferenceName,
            status: statusMap.get(task.taskReferenceName),
          },
        });
        for (const pid of currentIds) {
          edges.push({
            id: `e-${pid}-${loopId}`,
            source: pid,
            target: loopId,
            markerEnd: { type: MarkerType.ArrowClosed },
            style: { stroke: "#94a3b8" },
          });
        }

        const inner = layoutTasks(task.loopOver, [loopId], startX, y + Y_SPACING);
        for (const tid of inner.terminalIds) {
          edges.push({
            id: `e-loop-${tid}-${loopId}`,
            source: tid,
            target: loopId,
            markerEnd: { type: MarkerType.ArrowClosed },
            style: { stroke: "#a78bfa", strokeDasharray: "5,5" },
            animated: true,
          });
        }

        currentIds = [loopId];
        y = inner.maxY + Y_SPACING;
        maxX = Math.max(maxX, inner.maxX);
      } else {
        const tid = nextId();
        nodes.push({
          id: tid,
          type: "task",
          position: { x: startX, y },
          data: {
            label: task.name,
            taskType: type,
            refName: task.taskReferenceName,
            status: statusMap.get(task.taskReferenceName),
          },
        });
        for (const pid of currentIds) {
          edges.push({
            id: `e-${pid}-${tid}`,
            source: pid,
            target: tid,
            markerEnd: { type: MarkerType.ArrowClosed },
            style: { stroke: "#94a3b8" },
          });
        }
        currentIds = [tid];
        y += Y_SPACING;
      }
    }

    return { terminalIds: currentIds, maxX: Math.max(maxX, startX), maxY: y };
  }

  const { terminalIds, maxY } = layoutTasks(definitionTasks, [startId], 0, Y_SPACING);

  const endId = nextId();
  nodes.push({
    id: endId,
    type: "task",
    position: { x: 0, y: maxY },
    data: { label: t.diagramEnd, taskType: "END", refName: "", status: undefined },
  });

  const contentNodes = nodes.filter((n) => n.id !== startId && n.id !== endId);
  if (contentNodes.length > 0) {
    const minX = Math.min(...contentNodes.map((n) => n.position.x));
    const maxXVal = Math.max(...contentNodes.map((n) => n.position.x));
    const centerX = (minX + maxXVal) / 2;
    const startNode = nodes.find((n) => n.id === startId)!;
    const endNode = nodes.find((n) => n.id === endId)!;
    startNode.position.x = centerX;
    endNode.position.x = centerX;
  }
  for (const tid of terminalIds) {
    edges.push({
      id: `e-${tid}-${endId}`,
      source: tid,
      target: endId,
      markerEnd: { type: MarkerType.ArrowClosed },
      style: { stroke: "#94a3b8" },
    });
  }

  return { nodes, edges };
}
