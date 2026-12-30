//! Conductor's search expressions: `workflowType IN (a,b) AND startTime > 1700000000000`.
//! Conditions are joined by `AND`, operators are `=`, `<`, `>` and `IN`, and `*` is a
//! wildcard after `=`. Quotes around values are optional.

use super::error::EngineError;

/// Conditions on the `workflow` table, each starting with ` AND `.
pub(crate) fn workflow_conditions(query: Option<&str>) -> Result<String, EngineError> {
    conditions(query, workflow_column)
}

/// Conditions on the `task` table, each starting with ` AND `.
pub(crate) fn task_conditions(query: Option<&str>) -> Result<String, EngineError> {
    conditions(query, task_column)
}

/// The type clients see: that of a worker task is its name.
pub(crate) const VISIBLE_TYPE: &str =
    "(CASE WHEN task_type = 'SIMPLE' THEN task_def_name ELSE task_type END)";

fn task_column(field: &str) -> Option<&'static str> {
    Some(match field {
        "taskId" => "task_id",
        "taskType" => VISIBLE_TYPE,
        "taskDefName" => "task_def_name",
        "referenceTaskName" => "reference_task_name",
        "workflowId" => "workflow_instance_id",
        "status" => "status",
        "scheduledTime" => "scheduled_time",
        "startTime" => "start_time",
        "endTime" => "end_time",
        "updateTime" => "update_time",
        "workflowType" => {
            "(SELECT w.workflow_name FROM workflow w WHERE w.workflow_id = workflow_instance_id)"
        }
        _ => return None,
    })
}

/// Conditions on the `schedule_execution` table, each starting with ` AND `.
pub(crate) fn execution_conditions(query: Option<&str>) -> Result<String, EngineError> {
    conditions(query, execution_column)
}

fn execution_column(field: &str) -> Option<&'static str> {
    Some(match field {
        "executionId" => "execution_id",
        "scheduleName" => "schedule_name",
        "workflowName" | "workflowType" => "workflow_name",
        "workflowId" => "workflow_id",
        "state" | "status" => "state",
        "scheduledTime" => "scheduled_time",
        "executionTime" | "startTime" => "execution_time",
        _ => return None,
    })
}

/// Conductor's `sort`: a field, then `:ASC` or `:DESC`. Returns the field and
/// whether the order is descending.
pub(crate) fn sort_field(sort: Option<&str>) -> Option<(&str, bool)> {
    let sort = sort?.split(',').next()?.trim();
    let (field, order) = sort.split_once(':').unwrap_or((sort, "ASC"));
    (!field.is_empty()).then(|| (field, order.trim().eq_ignore_ascii_case("DESC")))
}

/// What to sort by, as SQL.
pub(crate) struct Order {
    pub column: String,
    pub descending: bool,
}

/// The newest come first unless `sort` says otherwise.
fn order_by(
    sort: Option<&str>,
    newest: &str,
    column: impl Fn(&str) -> Option<&'static str>,
) -> Result<Order, EngineError> {
    let Some((field, descending)) = sort_field(sort) else {
        return Ok(Order {
            column: newest.to_string(),
            descending: true,
        });
    };
    let column = match field {
        "version" => "workflow_version".to_string(),
        "priority" => "priority".to_string(),
        _ => {
            let column = column(field)
                .ok_or_else(|| EngineError::InvalidInput(format!("Cannot sort by {field}")))?;
            if field.ends_with("Time") {
                column.to_string()
            } else {
                // Sorted alike on every shard, and when their rows are merged
                format!("({column}) COLLATE \"C\"")
            }
        }
    };
    Ok(Order { column, descending })
}

pub(crate) fn execution_order(sort: Option<&str>) -> Result<Order, EngineError> {
    order_by(sort, "execution_time", execution_column)
}

pub(crate) fn workflow_order(sort: Option<&str>) -> Result<Order, EngineError> {
    order_by(sort, "start_time", workflow_column)
}

pub(crate) fn task_order(sort: Option<&str>) -> Result<Order, EngineError> {
    order_by(sort, "scheduled_time", task_column)
}

/// Free text to search for. Conductor clients send `*` for "anything".
pub(crate) fn free_text(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|t| !t.is_empty() && *t != "*")
}

/// Whether a workflow is an agent, or what its definition says it is.
pub(crate) const CLASSIFIER: &str = "COALESCE(NULLIF(TRIM(workflow_def->'metadata'->>'classifier'), ''), \
     CASE WHEN workflow_def->'metadata' ?| ARRAY['agent_sdk', 'agentDef'] THEN 'agent' ELSE 'workflow' END)";

fn workflow_column(field: &str) -> Option<&'static str> {
    Some(match field {
        "workflowId" => "workflow_id",
        "workflowType" | "workflowName" => "workflow_name",
        "version" => "workflow_version::text",
        "correlationId" => "correlation_id",
        "status" => "status",
        "startTime" => "start_time",
        "endTime" => "end_time",
        "updateTime" => "update_time",
        "parentWorkflowId" => "COALESCE(parent_workflow_id, '')",
        "classifier" => CLASSIFIER,
        _ => return None,
    })
}

fn conditions(
    query: Option<&str>,
    column: impl Fn(&str) -> Option<&'static str>,
) -> Result<String, EngineError> {
    let mut sql = String::new();
    let query = query.map(str::trim).filter(|q| !q.is_empty() && *q != "*");
    for part in query.into_iter().flat_map(|q| q.split(" AND ")) {
        let part = part.trim();
        let invalid = |why: &str| EngineError::InvalidInput(format!("{why} in query: {part}"));

        let name_end = part
            .find(|c: char| !c.is_ascii_alphabetic())
            .ok_or_else(|| invalid("Missing operator"))?;
        let (field, rest) = part.split_at(name_end);
        let column = column(field).ok_or_else(|| invalid("Unsupported field"))?;
        let rest = rest.trim_start();
        let (operator, values) = ["IN", "=", "<", ">"]
            .iter()
            .find_map(|op| rest.strip_prefix(op).map(|values| (*op, values)))
            .ok_or_else(|| invalid("Unsupported operator"))?;
        let mut values: Vec<String> = values
            .replace(['"', '\'', '(', ')'], "")
            .split(',')
            .map(|v| v.trim().to_string())
            .collect();

        let is_time = field.ends_with("Time");
        if is_time {
            for value in &mut values {
                let millis: i64 = value
                    .parse()
                    .map_err(|_| invalid("Time is not in epoch milliseconds"))?;
                *value = format!("to_timestamp({millis} / 1000.0)");
            }
        }
        let literal = |v: &String| {
            if is_time {
                v.clone()
            } else {
                format!("'{}'", v.replace('\'', "''"))
            }
        };

        sql.push_str(" AND ");
        match (operator, values.as_slice()) {
            ("=" | "IN", [value]) if !is_time && value.contains('*') => {
                let pattern = value
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
                    .replace('*', "%");
                sql.push_str(&format!("{column} LIKE {}", literal(&pattern)));
            }
            ("=" | "IN", values) => {
                let list: Vec<String> = values.iter().map(literal).collect();
                sql.push_str(&format!("{column} IN ({})", list.join(", ")));
            }
            (operator, [value]) => {
                sql.push_str(&format!("{column} {operator} {}", literal(value)));
            }
            _ => return Err(invalid("More than one value for < or >")),
        }
    }
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wf(query: &str) -> String {
        workflow_conditions(Some(query)).unwrap()
    }

    #[test]
    fn conditions_become_sql() {
        assert_eq!(wf("workflowType IN (a)"), " AND workflow_name IN ('a')");
        assert_eq!(
            wf("workflowType IN (a, 'b') AND status=\"FAILED\""),
            " AND workflow_name IN ('a', 'b') AND status IN ('FAILED')"
        );
        assert_eq!(
            wf("startTime>1500 AND endTime < 2000"),
            " AND start_time > to_timestamp(1500 / 1000.0) AND end_time < to_timestamp(2000 / 1000.0)"
        );
        assert_eq!(
            wf("workflowType = or_der*"),
            " AND workflow_name LIKE 'or\\_der%'"
        );
        assert_eq!(
            wf("parentWorkflowId=\"\""),
            " AND COALESCE(parent_workflow_id, '') IN ('')"
        );
        assert_eq!(
            task_conditions(Some("taskDefName=x")).unwrap(),
            " AND task_def_name IN ('x')"
        );
    }

    #[test]
    fn no_query_means_no_conditions() {
        for query in [None, Some(""), Some(" "), Some("*")] {
            assert_eq!(workflow_conditions(query).unwrap(), "");
            assert_eq!(free_text(query), None);
        }
        assert_eq!(free_text(Some("abc")), Some("abc"));
    }

    #[test]
    fn what_cannot_be_searched_is_an_error() {
        for query in [
            "nope=1",
            "status",
            "status LIKE x",
            "startTime>soon",
            "status > a,b",
            "status=x;DROP TABLE workflow AND 1=1",
        ] {
            assert!(workflow_conditions(Some(query)).is_err(), "{query}");
        }
    }

    #[test]
    fn values_cannot_leave_their_literal() {
        assert_eq!(wf("status=x' OR 1=1 --"), " AND status IN ('x OR 1=1 --')");
    }
}
