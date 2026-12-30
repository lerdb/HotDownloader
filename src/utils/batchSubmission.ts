import type { CreateTaskRequest, DuplicateAction, SongInfo } from '../types'
import type { BatchCreateItem } from '../api/taskTransport'

export interface SubmissionProgress {
    running: boolean
    stopping: boolean
    processed: number
    total: number
}

/** 停止后不再发起下一项；已经提交的请求完成后再报告整批停止。 */
export function createBatchSubmission(
    update: (state: SubmissionProgress) => void,
    interval = 0,
) {
    let controller: AbortController | undefined
    let pending: Promise<void> | undefined
    let state: SubmissionProgress = {
        running: false,
        stopping: false,
        processed: 0,
        total: 0,
    }
    const publish = () => update({ ...state })
    return {
        run<T>(
            items: readonly T[],
            submit: (item: T, signal: AbortSignal) => Promise<unknown>,
            weight: (item: T) => number = () => 1,
        ): Promise<void> {
            if (state.running)
                return Promise.reject(
                    new Error('已有一批任务正在提交，请先停止或等待完成'),
                )
            const current = new AbortController()
            controller = current
            state = {
                running: true,
                stopping: false,
                processed: 0,
                total: items.reduce((sum, item) => sum + weight(item), 0),
            }
            publish()
            pending = (async () => {
                try {
                    for (const item of items) {
                        if (current.signal.aborted) break
                        await submit(item, current.signal)
                        state.processed += weight(item)
                        publish()
                        if (
                            interval > 0 &&
                            !current.signal.aborted &&
                            state.processed < state.total
                        ) {
                            await new Promise<void>((resolve) => {
                                const done = () => {
                                    clearTimeout(timer)
                                    current.signal.removeEventListener(
                                        'abort',
                                        done,
                                    )
                                    resolve()
                                }
                                const timer = setTimeout(done, interval)
                                current.signal.addEventListener('abort', done, {
                                    once: true,
                                })
                            })
                        }
                    }
                } finally {
                    state.running = false
                    state.stopping = false
                    controller = undefined
                    publish()
                }
            })()
            return pending
        },
        stop(): Promise<void> {
            if (state.running) {
                state.stopping = true
                controller?.abort()
                publish()
            }
            return pending?.catch(() => {}) ?? Promise.resolve()
        },
    }
}

export interface DuplicateChoice {
    action: DuplicateAction
    applyToRest: boolean
}

/** 每次点击批量下载都创建独立会话，重名选择只在本次提交的各小批间共享。 */
export function createDownloadSubmission(
    desiredQuality: string,
    send: (requests: CreateTaskRequest[]) => Promise<BatchCreateItem[]>,
    ask: (title: string, signal: AbortSignal) => Promise<DuplicateChoice>,
) {
    let remembered: DuplicateAction | undefined
    const summary = {
        created: 0,
        existing: 0,
        skipped: 0,
        failures: [] as string[],
    }

    async function submit(batch: SongInfo[], signal: AbortSignal) {
        const pending: Array<{ song: SongInfo; title: string }> = []
        async function sendSongs(
            songs: SongInfo[],
            duplicateAction?: DuplicateAction,
        ) {
            if (signal.aborted) return
            const results = await send(
                songs.map((song) => ({
                    song,
                    desiredQuality,
                    duplicateAction,
                })),
            )
            for (const [index, result] of results.entries()) {
                const song = songs[index]!
                if ('Err' in result) {
                    summary.failures.push(`${song.title}：${result.Err}`)
                    continue
                }
                const value = result.Ok
                switch (value.outcome) {
                    case 'needs_confirmation':
                        if (duplicateAction)
                            summary.failures.push(
                                `${song.title}：文件状态已变化`,
                            )
                        else pending.push({ song, title: value.song_title })
                        break
                    case 'cancelled':
                        summary.skipped++
                        break
                    case 'existing':
                        summary.existing++
                        break
                    case 'created':
                        if (value.task.status === 'error')
                            summary.failures.push(
                                `${song.title}：${value.task.errorMsg || '创建任务失败'}`,
                            )
                        else summary.created++
                        break
                }
            }
        }
        await sendSongs(batch, remembered)
        while (pending.length && !signal.aborted) {
            const choice = await ask(pending[0]!.title, signal)
            if (signal.aborted) return
            if (choice.applyToRest) remembered = choice.action
            const conflicts = pending.splice(
                0,
                choice.applyToRest ? pending.length : 1,
            )
            if (choice.action === 'cancel') {
                summary.skipped += conflicts.length
            } else {
                // 已创建的歌曲不重发，仍让 Rust 重新检查实际文件与队列占用。
                await sendSongs(
                    conflicts.map(({ song }) => song),
                    choice.action,
                )
            }
        }
    }
    return { submit, summary }
}
