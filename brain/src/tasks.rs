//! Task store (tasks/__init__.py), in memory: the session never persisted it.
#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: i64,
    pub title: String,
    pub status: &'static str,
}

#[derive(Debug, Default)]
pub struct TaskStore {
    tasks: Vec<Task>,
    notes: Vec<(i64, Option<i64>, String)>,
}

impl TaskStore {
    fn deactivate(&mut self) {
        for t in &mut self.tasks {
            if t.status == "active" {
                t.status = "queued";
            }
        }
    }

    pub fn add(&mut self, title: &str, activate: bool) -> Task {
        let mut status = "queued";
        if activate || self.active().is_none() {
            self.deactivate();
            status = "active";
        }
        let t = Task { id: self.tasks.len() as i64 + 1, title: title.into(), status };
        self.tasks.push(t.clone());
        t
    }

    pub fn activate(&mut self, id: i64) -> Option<Task> {
        self.get(id)?;
        self.deactivate();
        self.set(id, "active")
    }

    pub fn done(&mut self, id: i64) -> Option<Task> {
        self.set(id, "done")
    }

    fn set(&mut self, id: i64, status: &'static str) -> Option<Task> {
        let t = self.tasks.iter_mut().find(|t| t.id == id)?;
        t.status = status;
        Some(t.clone())
    }

    pub fn get(&self, id: i64) -> Option<Task> {
        self.tasks.iter().find(|t| t.id == id).cloned()
    }

    pub fn active(&self) -> Option<Task> {
        self.tasks.iter().find(|t| t.status == "active").cloned()
    }

    pub fn list(&self) -> Vec<Task> {
        self.tasks.clone()
    }

    pub fn note(&mut self, text: &str, task_id: Option<i64>) {
        let id = task_id.or_else(|| self.active().map(|t| t.id));
        self.note_for(id, text);
    }

    pub fn note_for(&mut self, task_id: Option<i64>, text: &str) {
        let id = self.notes.len() as i64 + 1;
        self.notes.push((id, task_id, text.into()));
    }

    /// The last `limit` notes of a task (all tasks for None), oldest first.
    pub fn notes(&self, task_id: Option<i64>, limit: usize) -> Vec<String> {
        let all: Vec<&String> =
            self.notes.iter().filter(|(_, t, _)| task_id.is_none() || *t == task_id).map(|(_, _, s)| s).collect();
        all[all.len().saturating_sub(limit)..].iter().map(|s| s.to_string()).collect()
    }

    pub fn note_targets_since(&self, note_id: i64) -> Vec<(i64, Option<i64>)> {
        self.notes.iter().filter(|(id, _, _)| *id > note_id).map(|(id, t, _)| (*id, *t)).collect()
    }

    pub fn summary(&self) -> String {
        let s: Vec<String> = self
            .tasks
            .iter()
            .filter(|t| t.status != "done")
            .map(|t| format!("#{} [{}] {}", t.id, t.status, t.title))
            .collect();
        if s.is_empty() { "none".into() } else { s.join("\n") }
    }
}
