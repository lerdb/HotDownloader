import { defineStore } from 'pinia'
import { computed, ref, shallowReactive } from 'vue'
import { isNativeRuntime } from '../api/runtimeApi'
import { taskTransport } from '../api/taskTransport'
import { useSettingsStore } from './settingsStore'
import { reportAccountError } from '../api/accountEvents'
import type { BatchTaskResult } from '../api/taskTransport'
import type { QueueStatus, BatchControlRequest } from '../api/taskTransport'
import {
    createBatchSubmission,
    type SubmissionProgress,
} from '../utils/batchSubmission'
import type {
    SongInfo,
    TaskRecord,
    CreateTaskRequest,
    DuplicateAction,
} from '../types'

/** Rust 持有任务和状态流转；此 store 仅保存页面展示用的投影。 */
export const useTaskStore = defineStore('tasks', () => {
    // Map 保留快照/插入顺序。进度只改行对象，不触发列表重新过滤。
    const taskById = shallowReactive(new Map<string, TaskRecord>())
    const tasks = computed(() => Array.from(taskById.values()))
    const getTask = (id: string) => taskById.get(id)
    const counts = shallowReactive({
        total: 0,
        waiting: 0,
        downloading: 0,
        paused: 0,
        processing: 0,
        completed: 0,
        interrupted: 0,
        error: 0,
    })
    // 进度事件只增减受影响行的贡献，统计不依赖当前分页、筛选或历史记录总数。
    const emptyStats = {
        completedBytes: 0,
        remainingBytes: 0,
        unknownSizes: 0,
        speed: 0,
    }
    const stats = shallowReactive({ ...emptyStats })
    function account(task: TaskRecord, direction: 1 | -1) {
        const downloaded = Math.max(0, task.downloaded || 0)
        if (task.status === 'completed') {
            stats.completedBytes +=
                direction * (downloaded || task.fileSize || 0)
            return
        }
        if (
            task.audioCheckpoint ||
            (task.status !== 'waiting' && task.status !== 'downloading')
        )
            return
        if (task.status === 'downloading' && task.speed && task.speed > 0)
            stats.speed += direction * task.speed
        if (task.fileSize > 0)
            stats.remainingBytes +=
                direction * Math.max(0, task.fileSize - downloaded)
        else stats.unknownSizes += direction
    }

    const progress = new Map<string, TaskRecord>()
    let flushTimer: ReturnType<typeof setTimeout> | undefined
    function clearProgress() {
        clearTimeout(flushTimer)
        flushTimer = undefined
        progress.clear()
    }
    function flushProgress() {
        flushTimer = undefined
        for (const [id, next] of progress) {
            const row = getTask(id)
            if (row?.status === 'downloading') {
                account(row, -1)
                row.downloaded = next.downloaded
                row.fileSize = next.fileSize
                row.speed = next.speed
                account(row, 1)
            }
        }
        progress.clear()
    }

    function replaceTasks(snapshot: TaskRecord[]) {
        clearProgress()
        taskById.clear()
        Object.assign(stats, emptyStats)
        for (const key of Object.keys(counts) as (keyof typeof counts)[])
            counts[key] = 0
        for (const task of snapshot) upsert(task, undefined)
    }
    const batchSubmission = ref<SubmissionProgress>({
        running: false,
        stopping: false,
        processed: 0,
        total: 0,
    })
    const submission = createBatchSubmission((value) => {
        batchSubmission.value = value
    })
    const queueStatus = ref<QueueStatus>({
        paused: false,
        reason: null,
        consecutiveLinkFailures: 0,
    })
    let queueRevision = 0
    function applyQueue(status: QueueStatus) {
        queueRevision++
        const wasPaused = queueStatus.value.paused
        queueStatus.value = status
        if (status.paused && !wasPaused) void submission.stop()
    }
    async function refreshQueue() {
        const revision = ++queueRevision
        const status = await taskTransport.queueStatus()
        if (revision === queueRevision) applyQueue(status)
    }
    async function controlQueue(action: 'pause' | 'resume') {
        if (action === 'pause') void submission.stop()
        const result = await taskTransport.controlQueue(action)
        await refreshQueue()
        return result
    }
    async function controlTasks(request: BatchControlRequest) {
        if (request.action === 'remove') await submission.stop()
        const result = await taskTransport.controlTasks(request)
        if (request.action !== 'prioritize') await refreshQueue()
        return result
    }
    const connectionStatus = ref<
        'connecting' | 'connected' | 'reconnecting' | 'disconnected'
    >(isNativeRuntime() ? 'connected' : 'connecting')
    const lastServerActivityAt = ref<number | null>(null)
    let loading = false
    let lastPathWarningAt = 0
    let pendingEvents: Array<() => void> = []

    function projectEvent(apply: () => void) {
        // 加载快照期间收到的事件必须排队，快照落地后再重放，避免覆盖较新的状态。
        if (loading) {
            pendingEvents.push(apply)
        } else {
            apply()
        }
    }

    function upsert(task: TaskRecord, previous: TaskRecord | undefined) {
        if (
            previous?.status === 'downloading' &&
            task.status === 'downloading' &&
            previous.quality === task.quality &&
            previous.savePath === task.savePath
        ) {
            progress.set(task.id, task)
            flushTimer ??= setTimeout(flushProgress, 150)
            return
        }
        progress.delete(task.id)
        if (previous) account(previous, -1)
        else counts.total++
        account(task, 1)
        if (previous?.status !== task.status) {
            if (previous) counts[previous.status]--
            counts[task.status]++
        }
        taskById.set(task.id, shallowReactive(task))
    }

    let session = 0
    let snapshotRevision = 0
    async function loadTasks() {
        const current = session
        const revision = ++snapshotRevision
        loading = true
        try {
            const snapshot = await taskTransport.list()
            if (current === session && revision === snapshotRevision)
                replaceTasks(snapshot)
        } finally {
            if (current === session && revision === snapshotRevision) {
                loading = false
                const queued = pendingEvents
                pendingEvents = []
                queued.forEach((apply) => apply())
            }
        }
    }

    function createTask(
        song: SongInfo,
        desiredQuality: string,
        duplicateAction?: DuplicateAction,
    ) {
        const request: CreateTaskRequest = {
            song,
            desiredQuality,
            duplicateAction,
        }
        // 不在前端预写任务；命令返回及 task-updated 事件都以 Rust 的记录为准。
        return taskTransport.create(request)
    }

    async function cancelTask(taskId: string, deleteFile = false) {
        await taskTransport.cancel(taskId, deleteFile)
    }

    async function removeTasks(
        taskIds: string[],
        deleteFile = false,
    ): Promise<BatchTaskResult> {
        if (taskIds.length === 0) {
            return { succeeded: 0, failed: 0, errors: [] }
        }
        return taskTransport.remove(taskIds, deleteFile)
    }

    async function removeTask(taskId: string, deleteFile = false) {
        return removeTasks([taskId], deleteFile)
    }

    async function pauseTask(taskId: string) {
        await taskTransport.pause(taskId)
    }

    async function resumeTask(taskId: string) {
        await taskTransport.resume(taskId)
    }

    /** 分批恢复，以便中途停止，每批由 Rust 一次保存。 */
    async function resumeTasks(
        taskIds: string[],
    ): Promise<{ total: number; succeeded: number; failed: number }> {
        let succeeded = 0
        let failed = 0
        const batches: string[][] = []
        for (let i = 0; i < taskIds.length; i += 50)
            batches.push(taskIds.slice(i, i + 50))
        await submission.run(
            batches,
            async (ids) => {
                try {
                    const result = await taskTransport.controlTasks({
                        action: 'resume',
                        taskIds: ids,
                    })
                    succeeded += result.succeeded
                    failed += result.failed
                } catch (error) {
                    console.error('恢复任务失败:', error)
                    failed += ids.length
                }
            },
            (ids) => ids.length,
        )
        return { total: taskIds.length, succeeded, failed }
    }

    function retryTask(taskId: string, quality?: string): Promise<boolean> {
        // 后端统一处理重试次数、断点续传及音质降级；false 表示当前无法继续重试。
        return taskTransport.retry(taskId, quality)
    }

    /** 逐个发起重试命令，实际下载并发仍由 Rust 调度器控制。 */
    async function retryTasks(
        taskIds: string[],
        quality?: string,
    ): Promise<{ total: number; succeeded: number; failed: number }> {
        let succeeded = 0
        let failed = 0
        await submission.run(taskIds, async (id) => {
            try {
                if (
                    await retryTask(
                        id,
                        getTask(id)?.audioCheckpoint ? undefined : quality,
                    )
                ) {
                    succeeded++
                } else {
                    failed++
                }
            } catch (error) {
                console.error('重试任务失败:', id, error)
                failed++
            }
        })
        return { total: taskIds.length, succeeded, failed }
    }

    async function setupListeners(): Promise<() => void> {
        const current = ++session
        const native = isNativeRuntime()
        loading = native
        pendingEvents = []
        let receivedSnapshot = false
        let receivedQueue = false
        let fallback: ReturnType<typeof setTimeout> | undefined
        const unsubscribe = await taskTransport.subscribe({
            connection(status) {
                if (current !== session) return
                connectionStatus.value = status
                if (status !== 'connected') receivedQueue = false
            },
            activity(at) {
                if (current !== session) return
                lastServerActivityAt.value = at
            },
            settings(snapshot) {
                if (current !== session) return
                useSettingsStore().applyServerSnapshot(snapshot)
            },
            queue(status) {
                if (current !== session) return
                receivedQueue = true
                applyQueue(status)
            },
            snapshot(snapshot) {
                receivedSnapshot = true
                clearTimeout(fallback)
                // SSE 首帧已覆盖旧的 HTTP 回退请求及早于此帧的事件。
                if (current !== session) return
                snapshotRevision++
                loading = false
                pendingEvents = []
                replaceTasks(snapshot)
            },
            updated(task) {
                if (current !== session) return
                projectEvent(() => {
                    const previous = getTask(task.id)
                    upsert(task, previous)
                    if (
                        task.pathWarning &&
                        previous?.savePath !== task.savePath &&
                        Date.now() - lastPathWarningAt >= 5000
                    ) {
                        lastPathWarningAt = Date.now()
                        window.$notify?.warning({
                            title: '文件名过长已做截断处理',
                            description: task.pathWarning,
                            duration: 5000,
                        })
                    }

                    // 只在状态变化时提醒，下载进度事件不会反复弹通知。
                    if (previous && previous.status !== task.status) {
                        if (task.status === 'completed') {
                            window.$notify?.success({
                                title: '下载完成',
                                description: `歌曲“${task.songTitle}”已下载完成`,
                                duration: 3000,
                            })
                        } else if (task.status === 'error') {
                            reportAccountError(
                                task.platform,
                                task.errorMsg || '',
                            )
                            window.$notify?.error({
                                title: '下载失败',
                                description: `歌曲“${task.songTitle}”错误：${(task.errorMsg || '').slice(0, 100)}`,
                                duration: 3000,
                            })
                        }
                    }
                })
            },
            removed(taskId) {
                if (current !== session) return
                projectEvent(() => {
                    progress.delete(taskId)
                    const task = getTask(taskId)
                    if (task && taskById.delete(taskId)) {
                        account(task, -1)
                        counts[task.status]--
                        counts.total--
                    }
                })
            },
            // 兼容原生端和 Web 的收尾错误通知，任务最终状态以 task-updated 为准。
            metadataError(error) {
                if (current !== session) return
                const task = getTask(error.task_id)
                window.$notify?.warning({
                    title: '元数据写入失败',
                    description: `歌曲“${task?.songTitle ?? error.task_id}”元数据写入失败：${error.error_msg}`,
                    duration: 3000,
                })
            },
            loginRefreshFailed(message) {
                if (current !== session) return
                reportAccountError('qqmusic', 'QQ 音乐登录已失效')
                window.$notify?.error({
                    title: '登录刷新失败，请重新登录',
                    description: message,
                    duration: 5000,
                })
            },
        })
        // 只有 Web 首帧迟到时才拉取完整快照。拉取期间到达的 SSE 仍按顺序重放。
        if (!native && !receivedSnapshot) {
            fallback = setTimeout(() => {
                if (current === session && !receivedSnapshot) {
                    void loadTasks().catch((error) =>
                        console.error('加载任务失败:', error),
                    )
                }
            }, 5000)
        }
        let polling = false
        const poll = async () => {
            if (polling || receivedQueue || current !== session) return
            polling = true
            try {
                await refreshQueue()
            } catch {
                /* 连接状态由任务事件流展示。 */
            } finally {
                polling = false
            }
        }
        if (native) void poll()
        const timer = setInterval(poll, native ? 2000 : 30000)
        return () => {
            if (current === session) {
                session++
                queueRevision++
                connectionStatus.value = 'disconnected'
                lastServerActivityAt.value = null
                clearProgress()
                pendingEvents = []
                loading = false
            }
            clearTimeout(fallback)
            clearInterval(timer)
            unsubscribe()
        }
    }

    return {
        tasks,
        getTask,
        counts,
        stats,
        createBatch: taskTransport.createBatch,
        batchSubmission,
        runSubmission: submission.run,
        stopSubmission: submission.stop,
        queueStatus,
        controlQueue,
        controlTasks,
        connectionStatus,
        lastServerActivityAt,
        loadTasks,
        createTask,
        cancelTask,
        removeTasks,
        removeTask,
        pauseTask,
        resumeTask,
        resumeTasks,
        retryTask,
        retryTasks,
        setupListeners,
    }
})
