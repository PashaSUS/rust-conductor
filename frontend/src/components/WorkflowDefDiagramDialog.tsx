import { useState } from "react";
import type { TaskResult, WorkflowDef, WorkflowTask } from "@/api/conductor";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { JsonView } from "@/components/JsonView";
import { useThemeText } from "@/components/ThemeContext";
import WorkflowDiagram from "@/components/WorkflowDiagram";
import { X } from "lucide-react";

const NO_RUNTIME_TASKS: TaskResult[] = [];

/** Finds a task by reference name, also inside forks, switches and loops. */
function findTask(tasks: WorkflowTask[], refName: string): WorkflowTask | undefined {
  for (const task of tasks) {
    if (task.taskReferenceName === refName) return task;
    const nested = [
      ...(task.forkTasks ?? []),
      ...Object.values(task.decisionCases ?? {}),
      task.defaultCase ?? [],
      task.loopOver ?? [],
    ].flat();
    const found = findTask(nested, refName);
    if (found) return found;
  }
  return undefined;
}

/** Leaves out the fields that are not set, which are most of them. */
function setFields(task: WorkflowTask) {
  return Object.fromEntries(
    Object.entries(task).filter(([, v]) => v != null && v !== "" && !(typeof v === "object" && Object.keys(v).length === 0)),
  );
}

interface Props {
  def: WorkflowDef;
  onClose: () => void;
}

/** Read-only diagram of a workflow definition; clicking a task shows its settings. */
export function WorkflowDefDiagramDialog({ def, onClose }: Props) {
  const t = useThemeText();
  const [selected, setSelected] = useState<WorkflowTask | undefined>();

  return (
    <Dialog open onOpenChange={onClose}>
      <DialogContent className="max-w-6xl max-h-[90vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>{def.name} v{def.version} {"\u2014"} {t.diagram}</DialogTitle>
        </DialogHeader>
        <div className="relative min-w-0">
          {selected && (
            <div className="absolute left-3 top-3 z-10 w-80 border rounded-lg bg-muted shadow-lg">
              <div className="flex items-center justify-between p-3 border-b">
                <h4 className="font-semibold text-sm truncate">{selected.taskReferenceName}</h4>
                <Button variant="ghost" size="icon" className="h-6 w-6" onClick={() => setSelected(undefined)}>
                  <X className="h-3 w-3" />
                </Button>
              </div>
              <div className="p-3 text-xs">
                <JsonView data={setFields(selected)} maxHeight="30rem" />
              </div>
            </div>
          )}
          <WorkflowDiagram
            definitionTasks={def.tasks}
            runtimeTasks={NO_RUNTIME_TASKS}
            onTaskClick={(refName) => setSelected(findTask(def.tasks, refName))}
          />
        </div>
      </DialogContent>
    </Dialog>
  );
}
