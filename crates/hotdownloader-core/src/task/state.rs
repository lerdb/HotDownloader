use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::Mutex as AsyncMutex;

use super::contract::{AudioCheckpoint, TaskErrorKind, TaskRecord, TaskStatus};

/// 任务记录的持久化端口。实现可以是 Tauri Store 或普通 JSON 文件。
pub trait TaskRepository: Send + Sync {
    fn load(&self) -> Result<Vec<TaskRecord>, String>;
    fn save(&self, tasks: &[TaskRecord]) -> Result<(), String>;
}

/// 任务状态输出端口。传输层负责把完整记录推送给自己的订阅者。
pub trait TaskEventSink: Send + Sync {
    fn updated(&self, task: TaskRecord);
    fn removed(&self, task_id: &str);
}

/// Windows 默认文件系统上，大小写或分隔符不同的拼写可能指向同一文件。
/// 仅用于占用检查，保存路径和展示名称始终保留原文。
fn path_key(path: &str) -> std::borrow::Cow<'_, str> {
    #[cfg(windows)]
    {
        path.replace('/', "\\").to_lowercase().into()
    }
    #[cfg(not(windows))]
    {
        path.into()
    }
}

/// JSON 仍按插入顺序保存。索引只在内存中维护，与记录共用同一把锁。
#[derive(Default)]
struct TaskTable {
    rows: Vec<TaskRecord>,
    by_id: HashMap<String, usize>,
    by_path: HashMap<String, HashSet<String>>,
}

impl TaskTable {
    fn new(rows: Vec<TaskRecord>) -> Self {
        let mut table = Self {
            rows,
            ..Self::default()
        };
        for index in 0..table.rows.len() {
            table.add_index(index);
        }
        table
    }

    fn reserved(task: &TaskRecord) -> Option<&str> {
        task.save_path
            .as_deref()
            .filter(|_| task.status != TaskStatus::Completed)
    }

    fn add_index(&mut self, index: usize) {
        let row = &self.rows[index];
        self.by_id.insert(row.id.clone(), index);
        if let Some(path) = Self::reserved(row) {
            self.by_path
                .entry(path_key(path).into_owned())
                .or_default()
                .insert(row.id.clone());
        }
    }

    fn release_path(&mut self, old: &TaskRecord) {
        if let Some(path) = Self::reserved(old) {
            let key = path_key(path);
            if let Some(ids) = self.by_path.get_mut(key.as_ref()) {
                ids.remove(&old.id);
                if ids.is_empty() {
                    self.by_path.remove(key.as_ref());
                }
            }
        }
    }

    fn refresh_path(&mut self, index: usize, old: &TaskRecord) {
        if Self::reserved(old) != Self::reserved(&self.rows[index]) {
            self.release_path(old);
            if let Some(path) = Self::reserved(&self.rows[index]) {
                self.by_path
                    .entry(path_key(path).into_owned())
                    .or_default()
                    .insert(old.id.clone());
            }
        }
    }
}

/// Rust 持有任务记录和状态流转；前端通过快照及事件维护只读投影。
/// 所有持久化写入集中在这里，避免窗口关闭后任务状态丢失。
pub struct TaskState {
    repository: Arc<dyn TaskRepository>,
    events: Arc<dyn TaskEventSink>,
    tasks: Mutex<TaskTable>,
    // 串行化创建、重试和删除，防止并发任务抢占同一个下载路径。
    pub creation_lock: AsyncMutex<()>,
}

impl TaskState {
    pub fn load(
        repository: Arc<dyn TaskRepository>,
        events: Arc<dyn TaskEventSink>,
    ) -> Result<Self, String> {
        let mut tasks = repository.load()?;

        // 进程重启后下载器上下文已经不存在，未完成的任务要进入独立的中断状态。
        // 用户显式恢复时，服务会核对磁盘上的续传位置并重建下载器上下文。
        let mut changed = false;
        for task in &mut tasks {
            if task.status == TaskStatus::Error && task.error_kind.is_none() {
                task.error_kind = task.error_msg.as_deref().map(TaskErrorKind::classify);
            }
            if matches!(
                task.status,
                TaskStatus::Waiting
                    | TaskStatus::Downloading
                    | TaskStatus::Processing
                    | TaskStatus::Paused
            ) {
                task.status = TaskStatus::Interrupted;
                task.error_msg = None;
                task.speed = None;
                task.downloaded = task.audio_checkpoint.as_ref().map_or(0, |audio| audio.size);
                task.error_kind = None;
                changed = true;
            }
        }
        if changed {
            // 启动恢复的写盘失败不应阻断窗口打开。内存仍标记为中断，后续
            // 用户操作通过仓库报告写入错误；只读恢复模式不会覆盖原始数据。
            if let Err(error) = repository.save(&tasks) {
                log::warn!("保存启动恢复的任务状态失败: {error}");
            }
        }
        Ok(Self {
            repository,
            events,
            tasks: Mutex::new(TaskTable::new(tasks)),
            creation_lock: AsyncMutex::new(()),
        })
    }

    pub fn list(&self) -> Vec<TaskRecord> {
        self.tasks.lock().unwrap().rows.clone()
    }

    pub fn get(&self, id: &str) -> Option<TaskRecord> {
        let table = self.tasks.lock().unwrap();
        table.by_id.get(id).map(|&i| table.rows[i].clone())
    }

    pub(super) fn ids_in(&self, statuses: &[TaskStatus]) -> Vec<String> {
        self.tasks
            .lock()
            .unwrap()
            .rows
            .iter()
            .filter(|row| statuses.contains(&row.status))
            .map(|row| row.id.clone())
            .collect()
    }

    pub(super) fn has_active_duplicate(&self, task: &TaskRecord) -> bool {
        use super::identity::RecordingIdentity;
        let identity = RecordingIdentity::from(task);
        self.tasks.lock().unwrap().rows.iter().any(|other| {
            other.id != task.id
                && !matches!(other.status, TaskStatus::Completed | TaskStatus::Error)
                && identity.matches(RecordingIdentity::from(other))
        })
    }

    pub fn path_reserved(&self, path: &str) -> bool {
        self.path_reserved_except(path, "")
    }

    pub(super) fn path_reserved_in_batch(&self, path: &str, pending: &[TaskRecord]) -> bool {
        if self.path_reserved(path) {
            return true;
        }
        let key = path_key(path);
        pending
            .iter()
            .filter_map(TaskTable::reserved)
            .any(|saved| path_key(saved) == key)
    }

    pub fn path_reserved_except(&self, path: &str, except_id: &str) -> bool {
        self.tasks
            .lock()
            .unwrap()
            .by_path
            .get(path_key(path).as_ref())
            .is_some_and(|ids| ids.iter().any(|id| id != except_id))
    }

    pub fn insert(&self, task: TaskRecord) -> Result<(), String> {
        self.insert_many(&[task])
    }

    pub fn insert_many(&self, records: &[TaskRecord]) -> Result<(), String> {
        if records.is_empty() {
            return Ok(());
        }
        let mut table = self.tasks.lock().unwrap();
        let ids: std::collections::HashSet<_> = records.iter().map(|t| &t.id).collect();
        if ids.len() != records.len() || ids.iter().any(|id| table.by_id.contains_key(*id)) {
            return Err("任务 ID 已存在".into());
        }
        let tasks = &mut table.rows;
        let old_len = tasks.len();
        tasks.extend_from_slice(records);
        if let Err(e) = self.persist(tasks) {
            tasks.truncate(old_len);
            return Err(e);
        }
        for index in old_len..table.rows.len() {
            table.add_index(index);
        }
        for task in records {
            self.events.updated(task.clone());
        }
        Ok(())
    }

    /// 仅复制匹配的历史记录，文件系统查询在释放任务锁后进行。
    pub(super) fn matching(&self, song: &super::contract::SongInput) -> Vec<TaskRecord> {
        use super::identity::RecordingIdentity;
        let identity = RecordingIdentity::from(song);
        self.tasks
            .lock()
            .unwrap()
            .rows
            .iter()
            .filter(|task| RecordingIdentity::from(*task).matches(identity))
            .cloned()
            .collect()
    }

    pub fn update(
        &self,
        id: &str,
        persist: bool,
        change: impl FnOnce(&mut TaskRecord),
    ) -> Result<TaskRecord, String> {
        let mut table = self.tasks.lock().unwrap();
        let index = *table.by_id.get(id).ok_or("任务不存在")?;
        let tasks = &mut table.rows;
        let old = tasks[index].clone();
        change(&mut tasks[index]);
        if tasks[index].id != old.id {
            tasks[index] = old;
            return Err("不能修改任务 ID".into());
        }
        if tasks[index].status != TaskStatus::Error {
            tasks[index].error_kind = None;
        } else if tasks[index].error_msg != old.error_msg || tasks[index].error_kind.is_none() {
            tasks[index].error_kind = tasks[index]
                .error_msg
                .as_deref()
                .map(TaskErrorKind::classify);
        }
        if persist {
            // 稳定的状态变化必须落盘；高频进度则由调用方选择只更新内存。
            if let Err(e) = self.persist(tasks) {
                tasks[index] = old;
                return Err(e);
            }
        }
        let task = tasks[index].clone();
        table.refresh_path(index, &old);
        self.events.updated(task.clone());
        Ok(task)
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        if self.remove_many(&[id.to_owned()])? == 0 {
            return Err("任务不存在".into());
        }
        Ok(())
    }

    /// 批量状态变更只持久化一次，保存失败时恢复整批且不广播。
    pub fn update_many(
        &self,
        ids: &[String],
        mut change: impl FnMut(&mut TaskRecord) -> bool,
    ) -> Result<Vec<TaskRecord>, String> {
        let mut table = self.tasks.lock().unwrap();
        let mut positions: Vec<_> = ids
            .iter()
            .filter_map(|id| table.by_id.get(id).copied())
            .collect();
        positions.sort_unstable();
        positions.dedup();
        let tasks = &mut table.rows;
        let mut old = Vec::new();
        let mut changed = Vec::new();
        for index in positions {
            let task = &mut tasks[index];
            let previous = task.clone();
            if change(task) && task.id == previous.id {
                old.push((index, previous));
                changed.push(task.clone());
            } else {
                *task = previous;
            }
        }
        if !changed.is_empty() {
            if let Err(error) = self.persist(tasks) {
                for (index, task) in old {
                    tasks[index] = task;
                }
                return Err(error);
            }
            for (index, task) in old {
                table.refresh_path(index, &task);
            }
            for task in &changed {
                self.events.updated(task.clone());
            }
        }
        Ok(changed)
    }

    pub fn remove_many(&self, ids: &[String]) -> Result<usize, String> {
        let mut table = self.tasks.lock().unwrap();
        let ids: HashSet<_> = ids
            .iter()
            .filter(|id| table.by_id.contains_key(*id))
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        // 移动记录，避免为删除几条任务深拷贝全部历史及音质快照。
        let mut removed = Vec::with_capacity(ids.len());
        let original = std::mem::take(&mut table.rows);
        table.rows = Vec::with_capacity(original.len().saturating_sub(ids.len()));
        for (index, row) in original.into_iter().enumerate() {
            if ids.contains(&row.id) {
                removed.push((index, row));
            } else {
                table.rows.push(row);
            }
        }
        if let Err(error) = self.persist(&table.rows) {
            let kept = std::mem::take(&mut table.rows);
            let mut kept = kept.into_iter();
            let mut deleted = removed.into_iter().peekable();
            let count = kept.len() + deleted.len();
            for index in 0..count {
                let row = if deleted.peek().is_some_and(|(i, _)| *i == index) {
                    deleted.next().unwrap().1
                } else {
                    kept.next().unwrap()
                };
                table.rows.push(row);
            }
            return Err(error);
        }
        for (_, task) in &removed {
            table.release_path(task);
            table.by_id.remove(&task.id);
        }
        let TaskTable { rows, by_id, .. } = &mut *table;
        for (i, row) in rows.iter().enumerate().skip(removed[0].0) {
            if let Some(position) = by_id.get_mut(&row.id) {
                *position = i;
            }
        }
        for (_, task) in &removed {
            self.events.removed(&task.id);
        }
        Ok(removed.len())
    }

    fn persist(&self, tasks: &[TaskRecord]) -> Result<(), String> {
        self.repository.save(tasks)
    }

    pub fn progress(&self, id: &str, downloaded: u64, total: u64, speed: u64) {
        let mut table = self.tasks.lock().unwrap();
        let Some(&index) = table.by_id.get(id) else {
            return;
        };
        let tasks = &mut table.rows;
        // 迟到的进度事件不得改写已结束、等待恢复或正在处理元数据的任务。
        if matches!(
            tasks[index].status,
            TaskStatus::Paused
                | TaskStatus::Completed
                | TaskStatus::Error
                | TaskStatus::Interrupted
                | TaskStatus::Processing
        ) {
            return;
        }
        // 仓库每次保存都会重新写入整张任务表。进度事件很频繁，
        // 所以仅在首次进度触发 Waiting -> Downloading 时持久化；
        // 后续 downloaded/speed 更新内存和前端投影，不做每片段整表写盘。
        let needs_persist = tasks[index].status == TaskStatus::Waiting;
        let previous = needs_persist.then(|| tasks[index].clone());
        {
            let task = &mut tasks[index];
            task.downloaded = downloaded;
            task.file_size = total;
            task.speed = Some(speed);
            if task.status == TaskStatus::Waiting {
                task.status = TaskStatus::Downloading;
            }
            task.error_msg = None;
        }
        if let Some(previous) = previous {
            if let Err(e) = self.persist(tasks) {
                tasks[index] = previous;
                log::warn!("更新下载进度失败 {id}: {e}");
                return;
            }
        }
        self.events.updated(tasks[index].clone());
    }

    pub fn file_complete(
        &self,
        id: &str,
        checkpoint: Option<&AudioCheckpoint>,
    ) -> Result<(), String> {
        // 文件传输结束后还有元数据等收尾操作，不能提前标记为 Completed。
        self.update(id, true, |task| {
            task.status = TaskStatus::Processing;
            task.audio_checkpoint = checkpoint.cloned();
            if let Some(audio) = checkpoint {
                task.file_size = audio.size;
            }
            task.downloaded = task.file_size;
            task.speed = None;
        })
        .map(|_| ())
    }

    pub fn completed(&self, id: &str, path: &str) -> Result<(), String> {
        // 只有收尾成功后才记录最终文件路径，供“打开文件位置”和删除文件使用。
        self.update(id, true, |task| {
            task.status = TaskStatus::Completed;
            task.audio_checkpoint = None;
            task.file_path = Some(path.to_string());
            task.downloaded = task.file_size;
            task.speed = None;
            task.error_msg = None;
        })
        .map(|_| ())
    }

    pub fn failed(&self, id: &str, message: &str, offset: Option<u64>) {
        // offset 来自下载器时优先使用；缺省时保留现有进度，重试时再核对实际文件。
        if let Err(e) = self.update(id, true, |task| {
            task.status = TaskStatus::Error;
            task.error_msg = Some(message.to_string());
            task.speed = None;
            if let Some(offset) = offset {
                task.downloaded = offset;
            }
        }) {
            // 存储持续不可用时仍向当前会话报告失败，避免退出的 worker 一直显示为处理中。
            log::warn!("更新任务错误状态失败 {id}: {e}");
            let _ = self.update(id, false, |task| {
                task.status = TaskStatus::Error;
                task.error_msg = Some(format!("{message}（任务记录未保存：{e}）"));
                task.speed = None;
                if let Some(offset) = offset {
                    task.downloaded = offset;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    struct MemoryRepository {
        rows: Mutex<Vec<TaskRecord>>,
        saves: AtomicUsize,
        fail_save: AtomicBool,
    }

    impl MemoryRepository {
        fn new(rows: Vec<TaskRecord>) -> Self {
            Self {
                rows: Mutex::new(rows),
                saves: AtomicUsize::new(0),
                fail_save: AtomicBool::new(false),
            }
        }
    }

    impl TaskRepository for MemoryRepository {
        fn load(&self) -> Result<Vec<TaskRecord>, String> {
            Ok(self.rows.lock().unwrap().clone())
        }

        fn save(&self, tasks: &[TaskRecord]) -> Result<(), String> {
            if self.fail_save.load(Ordering::SeqCst) {
                return Err("模拟写盘失败".into());
            }
            *self.rows.lock().unwrap() = tasks.to_vec();
            self.saves.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordedEvents(Mutex<Vec<String>>);

    impl TaskEventSink for RecordedEvents {
        fn updated(&self, task: TaskRecord) {
            self.0.lock().unwrap().push(format!("updated:{}", task.id));
        }

        fn removed(&self, task_id: &str) {
            self.0.lock().unwrap().push(format!("removed:{task_id}"));
        }
    }

    fn task(status: TaskStatus) -> TaskRecord {
        let mut task: TaskRecord = serde_json::from_value(serde_json::json!({
            "id": "task-1", "platform": "qqmusic", "songId": 1, "songMid": "mid",
            "songTitle": "歌曲", "artist": "歌手", "album": "专辑",
            "filename": "song.mp3", "quality": "320kmp3", "status": "waiting",
            "fileSize": 100, "downloaded": 0, "retryCount": 0, "addedAt": 1
        }))
        .unwrap();
        task.status = status;
        task
    }

    #[test]
    fn indexes_follow_path_changes_and_partial_removal_rollback() {
        let repository = Arc::new(MemoryRepository::new(vec![]));
        let state =
            TaskState::load(repository.clone(), Arc::new(RecordedEvents::default())).unwrap();
        let rows: Vec<_> = (0..6)
            .map(|i| {
                let mut row = task(TaskStatus::Waiting);
                row.id = i.to_string();
                row.save_path = Some(format!("{i}.mp3"));
                row
            })
            .collect();
        state.insert_many(&rows).unwrap();
        let ids = ["1".to_string(), "4".to_string()];
        repository.fail_save.store(true, Ordering::SeqCst);
        assert!(state.remove_many(&ids).is_err());
        assert!(state
            .update("2", true, |t| t.save_path = Some("new.mp3".into()))
            .is_err());
        assert!(!state.path_reserved("new.mp3"));
        for row in &rows {
            assert_eq!(state.get(&row.id).unwrap().save_path, row.save_path);
            assert!(state.path_reserved(row.save_path.as_deref().unwrap()));
        }
        repository.fail_save.store(false, Ordering::SeqCst);
        assert_eq!(state.remove_many(&ids).unwrap(), 2);
        assert!(!state.path_reserved("1.mp3"));
        assert!(state.get("4").is_none());
        state
            .update("2", true, |t| t.save_path = Some("new.mp3".into()))
            .unwrap();
        assert!(!state.path_reserved("2.mp3"));
        assert!(state.path_reserved("new.mp3"));
        assert!(!state.path_reserved_except("new.mp3", "2"));
        state.completed("2", "new.mp3").unwrap();
        assert!(!state.path_reserved("new.mp3"));
        assert_eq!(state.get("5").unwrap().id, "5");
    }

    #[test]
    fn bulk_mutations_save_once_and_roll_back_without_events_on_failure() {
        let records = (0..50)
            .map(|index| {
                let mut record = task(TaskStatus::Error);
                record.id = format!("bulk-{index}");
                record
            })
            .collect::<Vec<_>>();
        let ids = records
            .iter()
            .map(|task| task.id.clone())
            .collect::<Vec<_>>();
        let repository = Arc::new(MemoryRepository::new(records));
        let events = Arc::new(RecordedEvents::default());
        let state = TaskState::load(repository.clone(), events.clone()).unwrap();
        repository.fail_save.store(true, Ordering::SeqCst);
        assert!(state
            .update_many(&ids, |task| {
                task.status = TaskStatus::Paused;
                true
            })
            .is_err());
        assert!(state
            .list()
            .iter()
            .all(|task| task.status == TaskStatus::Error));
        assert!(events.0.lock().unwrap().is_empty());
        repository.fail_save.store(false, Ordering::SeqCst);
        assert_eq!(
            state
                .update_many(&ids, |task| {
                    task.status = TaskStatus::Paused;
                    true
                })
                .unwrap()
                .len(),
            50
        );
        assert_eq!(repository.saves.load(Ordering::SeqCst), 1);
        repository.fail_save.store(true, Ordering::SeqCst);
        assert!(state.remove_many(&ids).is_err());
        assert_eq!(state.list().len(), 50);
        assert_eq!(events.0.lock().unwrap().len(), 50);
        repository.fail_save.store(false, Ordering::SeqCst);
        assert_eq!(state.remove_many(&ids).unwrap(), 50);
        assert_eq!(repository.saves.load(Ordering::SeqCst), 2);
        assert_eq!(events.0.lock().unwrap().len(), 100);
        assert!(state.list().is_empty());
    }

    #[test]
    fn restart_marks_interrupted_tasks_and_saves_without_emitting() {
        let active = [
            TaskStatus::Waiting,
            TaskStatus::Downloading,
            TaskStatus::Paused,
            TaskStatus::Processing,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, status)| {
            let mut record = task(status);
            record.id = format!("task-{index}");
            record.retry_count = 2;
            record
        })
        .collect();
        let repository = Arc::new(MemoryRepository::new(active));
        let events = Arc::new(RecordedEvents::default());

        let state = TaskState::load(repository.clone(), events.clone()).unwrap();

        for record in state.list() {
            assert_eq!(record.status, TaskStatus::Interrupted);
            assert_eq!(record.error_msg, None);
            assert_eq!(record.retry_count, 2);
        }
        assert_eq!(repository.saves.load(Ordering::SeqCst), 1);
        assert!(events.0.lock().unwrap().is_empty());
    }

    #[test]
    fn restart_still_loads_interrupted_tasks_when_storage_is_read_only() {
        let repository = Arc::new(MemoryRepository::new(vec![task(TaskStatus::Waiting)]));
        repository.fail_save.store(true, Ordering::SeqCst);
        let events = Arc::new(RecordedEvents::default());
        let state = TaskState::load(repository.clone(), events.clone()).unwrap();

        assert_eq!(state.list()[0].status, TaskStatus::Interrupted);
        assert_eq!(
            repository.rows.lock().unwrap()[0].status,
            TaskStatus::Waiting
        );
        assert!(events.0.lock().unwrap().is_empty());
        let mut new_task = task(TaskStatus::Completed);
        new_task.id = "new-task".into();
        assert!(state.insert(new_task).is_err());
        assert_eq!(state.list().len(), 1);
    }

    #[test]
    fn restart_keeps_existing_terminal_states() {
        let mut ordinary_error = task(TaskStatus::Error);
        ordinary_error.error_msg = Some("网络连接失败".into());
        let mut completed = task(TaskStatus::Completed);
        completed.id = "task-2".into();
        let mut interrupted = task(TaskStatus::Interrupted);
        interrupted.id = "task-3".into();
        let repository = Arc::new(MemoryRepository::new(vec![
            ordinary_error,
            completed,
            interrupted,
        ]));
        let state =
            TaskState::load(repository.clone(), Arc::new(RecordedEvents::default())).unwrap();

        assert_eq!(state.list()[0].status, TaskStatus::Error);
        assert_eq!(state.list()[1].status, TaskStatus::Completed);
        assert_eq!(state.list()[2].status, TaskStatus::Interrupted);
        assert_eq!(repository.saves.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn failed_save_rolls_back_and_does_not_emit() {
        let repository = Arc::new(MemoryRepository::new(Vec::new()));
        let events = Arc::new(RecordedEvents::default());
        let state = TaskState::load(repository.clone(), events.clone()).unwrap();
        repository.fail_save.store(true, Ordering::SeqCst);

        assert!(state.insert(task(TaskStatus::Waiting)).is_err());
        assert!(state.list().is_empty());
        assert!(events.0.lock().unwrap().is_empty());
    }

    #[test]
    fn batch_insert_is_atomic_and_failed_completion_never_broadcasts_success() {
        let repository = Arc::new(MemoryRepository::new(Vec::new()));
        let events = Arc::new(RecordedEvents::default());
        let state = TaskState::load(repository.clone(), events.clone()).unwrap();
        let mut second = task(TaskStatus::Waiting);
        second.id = "second".into();
        let records = [task(TaskStatus::Processing), second];
        repository.fail_save.store(true, Ordering::SeqCst);
        assert!(state.insert_many(&records).is_err());
        assert!(events.0.lock().unwrap().is_empty());
        assert!(state.list().is_empty());
        repository.fail_save.store(false, Ordering::SeqCst);
        state.insert_many(&records).unwrap();
        assert_eq!(repository.saves.load(Ordering::SeqCst), 1);
        repository.fail_save.store(true, Ordering::SeqCst);
        assert!(state.completed("task-1", "song.mp3").is_err());
        assert_eq!(events.0.lock().unwrap().len(), 2);
        state.failed("task-1", "无法记录完成状态", None);
        assert_eq!(state.get("task-1").unwrap().status, TaskStatus::Error);
        assert_eq!(
            repository.rows.lock().unwrap()[0].status,
            TaskStatus::Processing
        );
    }

    #[test]
    fn progress_persists_only_the_first_state_transition() {
        let repository = Arc::new(MemoryRepository::new(Vec::new()));
        let events = Arc::new(RecordedEvents::default());
        let state = TaskState::load(repository.clone(), events.clone()).unwrap();
        state.insert(task(TaskStatus::Waiting)).unwrap();

        state.progress("task-1", 10, 100, 5);
        state.progress("task-1", 20, 100, 5);

        assert_eq!(state.list()[0].downloaded, 20);
        assert_eq!(repository.saves.load(Ordering::SeqCst), 2);
        assert_eq!(repository.rows.lock().unwrap()[0].downloaded, 10);
        assert_eq!(events.0.lock().unwrap().len(), 3);
    }
}
