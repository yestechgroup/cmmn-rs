//! Task definitions.

use crate::ids::RoleId;

/// The type of a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TaskType {
    /// A human task.
    User,
    /// A task invoking a process.
    Process,
    /// A task invoking a decision (DMN).
    Decision,
    /// A task starting a child case.
    CaseTask,
    /// A task with no behavior.
    Empty,
}

/// How a task instance is planned (created) at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PlanningMode {
    /// No planning behavior defined.
    None,
    /// Planned manually by a case user.
    Manual,
    /// Planned automatically when entry criteria are satisfied.
    Automatic,
}

/// Definition of a task plan item.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TaskDefinition {
    /// The task type.
    pub task_type: TaskType,
    /// The role required to perform the task, if any.
    pub required_role: Option<RoleId>,
    /// How the task is planned.
    pub planning_mode: PlanningMode,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_through_json() {
        let task = TaskDefinition {
            task_type: TaskType::User,
            required_role: Some(RoleId::new("claimant")),
            planning_mode: PlanningMode::Manual,
        };
        let json = serde_json::to_string(&task).unwrap();
        let back: TaskDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back, task);
    }

    #[test]
    fn task_type_serializes_as_string() {
        let json = serde_json::to_string(&TaskType::CaseTask).unwrap();
        assert_eq!(json, "\"CaseTask\"");
    }
}
