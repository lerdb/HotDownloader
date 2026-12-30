import { h, ref } from 'vue'
import { useRouter } from 'vue-router'
import { useDialog, useNotification, NButton, NCheckbox } from 'naive-ui'
import {
    createDownloadSubmission,
    type DuplicateChoice,
} from '../utils/batchSubmission'
import type { Quality, SongInfo, QualityItem, DuplicateAction } from '../types'
import { useSettingsStore } from '../stores/settingsStore'
import { useTaskStore } from '../stores/taskStore'
import QualitySelector from '../components/music/QualitySelector.vue'

/** 只处理用户交互：音质选择、重名确认及通知。品质降级、路径与重试由 Rust 决定。 */
export function useDownloadActions() {
    const dialog = useDialog()
    const router = useRouter()
    const notification = useNotification()
    const settingsStore = useSettingsStore()
    const taskStore = useTaskStore()

    /** 只收集用户选择的品质标签，不在页面上做降级或文件名推断。 */
    function askQuality(
        qualities: QualityItem[],
        title = '选择下载音质',
    ): Promise<string> {
        return new Promise((resolve, reject) => {
            const compRef = ref<InstanceType<typeof QualitySelector>>()
            const d = dialog.create({
                title,
                content: () => h(QualitySelector, { qualities, ref: compRef }),
                positiveText: '确定',
                negativeText: '取消',
                onPositiveClick: () => {
                    const val = compRef.value?.selected
                    if (val) {
                        resolve(val)
                    } else {
                        reject(new Error('未选择品质'))
                    }
                    d.destroy()
                },
                onNegativeClick: () => {
                    reject(new Error('用户取消'))
                    d.destroy()
                },
                onClose: () => reject(new Error('用户取消')),
            })
        })
    }

    /** Rust 返回重名确认请求后，再向用户询问覆盖、保留两份或取消。 */
    function askDuplicateAction(
        songTitle: string,
        signal?: AbortSignal,
    ): Promise<DuplicateChoice> {
        const applyToRest = ref(false)
        return new Promise((resolve) => {
            let settled = false
            const finish = (choice: DuplicateAction, explicit = true) => {
                if (settled) return
                settled = true
                signal?.removeEventListener('abort', abort)
                resolve({
                    action: choice,
                    applyToRest: explicit && !!signal && applyToRest.value,
                })
                d.destroy()
            }
            const abort = () => finish('cancel', false)
            const d = dialog.create({
                title: '文件已存在',
                content: () =>
                    h('div', [
                        h(
                            'div',
                            { style: { overflowWrap: 'anywhere' } },
                            `歌曲“${songTitle}”已下载或存在同名文件。`,
                        ),
                        signal
                            ? h(
                                  NCheckbox,
                                  {
                                      style: { marginTop: '12px' },
                                      checked: applyToRest.value,
                                      'onUpdate:checked': (
                                          checked: boolean,
                                      ) => {
                                          applyToRest.value = checked
                                      },
                                  },
                                  () => '将此选择应用到本次批量下载的后续冲突',
                              )
                            : null,
                    ]),
                action: () => [
                    h(
                        NButton,
                        {
                            size: 'small',
                            onClick: () => {
                                finish('overwrite')
                            },
                        },
                        { default: () => '覆盖' },
                    ),
                    h(
                        NButton,
                        {
                            size: 'small',
                            type: 'primary',
                            onClick: () => {
                                finish('rename')
                            },
                        },
                        { default: () => '保留两份' },
                    ),
                    h(
                        NButton,
                        {
                            size: 'small',
                            type: 'error',
                            onClick: () => {
                                finish('cancel')
                            },
                        },
                        { default: () => (signal ? '跳过' : '取消') },
                    ),
                ],
                onClose: abort,
                onMaskClick: abort,
                onEsc: abort,
            })
            signal?.addEventListener('abort', abort, { once: true })
            if (signal?.aborted) abort()
        })
    }

    async function submitSong(
        song: SongInfo,
        quality: string,
    ): Promise<'created' | 'error' | 'cancelled'> {
        let result = await taskStore.createTask(song, quality)
        if (result.outcome === 'needs_confirmation') {
            const { action: choice } = await askDuplicateAction(
                result.song_title,
            )
            if (choice === 'cancel') return 'cancelled'
            result = await taskStore.createTask(song, quality, choice)
        }
        if (result.outcome === 'cancelled') {
            return 'cancelled'
        }
        if (result.outcome === 'needs_confirmation') {
            throw new Error('文件状态已变化，请重新添加任务')
        }
        if (result.task.status === 'error') {
            return 'error'
        }
        return 'created'
    }

    async function downloadSingle(
        song: SongInfo,
        forceQuality?: Quality,
    ): Promise<void> {
        try {
            let quality = forceQuality ?? settingsStore.settings.defaultQuality
            if (quality === 'ask') {
                try {
                    quality = await askQuality(song.qualities)
                } catch {
                    return
                }
            }
            // 设置有防抖写盘；先刷入存储，保证 Rust 读取的是用户当前选择。
            await settingsStore.flushSettings()
            const outcome = await submitSong(song, quality)
            if (outcome === 'error') {
                notification.warning({
                    title: '下载提示',
                    description: `歌曲“${song.title}”所选音质不可用，已标记为错误`,
                })
            }
            if (outcome !== 'cancelled' && settingsStore.settings.jumpToTask) {
                router.push('/task')
            }
        } catch (error: any) {
            console.error('下载失败:', error)
            notification.error({
                title: '下载失败',
                description: error?.message || String(error),
            })
        }
    }

    async function batchDownload(songs: SongInfo[]): Promise<void> {
        try {
            let quality = settingsStore.settings.defaultQuality
            if (quality === 'ask') {
                // 批量操作只询问一次用户偏好的品质；每首歌是否可用由 Rust 逐一判断。
                const union = new Map<string, QualityItem>()
                for (const song of songs) {
                    for (const item of song.qualities) {
                        union.set(item.quality, item)
                    }
                }
                if (union.size === 0) {
                    quality = ''
                } else {
                    try {
                        quality = await askQuality([...union.values()])
                    } catch {
                        return
                    }
                }
            }
            await settingsStore.flushSettings()
            const batches: SongInfo[][] = []
            for (let i = 0; i < songs.length; i += 20) {
                batches.push(songs.slice(i, i + 20))
            }
            const { submit, summary } = createDownloadSubmission(
                quality,
                taskStore.createBatch,
                askDuplicateAction,
            )
            await taskStore.runSubmission(
                batches,
                submit,
                (batch) => batch.length,
            )
            const { created, existing, skipped, failures } = summary
            const stopped =
                created + existing + skipped + failures.length < songs.length
            notification[failures.length ? 'warning' : 'info']({
                title: stopped ? '已停止后续提交' : '批量提交完成',
                description: [
                    `新增 ${created} 首，已有任务 ${existing} 首，跳过 ${skipped} 首，失败 ${failures.length} 首`,
                    ...failures.slice(0, 3),
                ]
                    .join('。')
                    .slice(0, 350),
                duration: 4500,
            })
            if (settingsStore.settings.jumpToTask) {
                router.push('/task')
            }
        } catch (error: any) {
            console.error('批量下载失败:', error)
            notification.error({
                title: '批量下载失败',
                description: error?.message || String(error),
            })
        }
    }

    async function retryTask(taskId: string): Promise<void> {
        try {
            const task = taskStore.getTask(taskId)
            if (!task) throw new Error('任务不存在')
            let quality: string | undefined
            if (!task.audioCheckpoint) {
                if (!task.availableQualities?.length)
                    throw new Error('任务缺少音质信息，请重新添加下载')
                try {
                    quality = await askQuality(
                        task.availableQualities,
                        '选择重试音质',
                    )
                } catch {
                    return
                }
            }
            await settingsStore.flushSettings()
            // 错误重试由 Rust 决定计数、续传和降级；中断任务使用独立的 resume 命令。
            if (!(await taskStore.retryTask(taskId, quality))) {
                notification.warning({
                    title: '重试失败',
                    description: '任务未重新入队，请查看任务状态',
                })
            }
        } catch (error: any) {
            notification.error({
                title: '重试失败',
                description: error?.message || String(error),
            })
        }
    }

    async function retryTasksWithQuality(taskIds: string[]) {
        const union = new Map<string, QualityItem>()
        let needsQuality = false
        for (const id of taskIds) {
            const task = taskStore.getTask(id)
            if (task?.audioCheckpoint) continue
            needsQuality = true
            for (const quality of task?.availableQualities ?? [])
                union.set(quality.quality, quality)
        }
        let quality: string | undefined
        if (needsQuality) {
            if (!union.size) throw new Error('任务缺少音质信息，请重新添加下载')
            try {
                quality = await askQuality(
                    [...union.values()],
                    '选择批量重试音质',
                )
            } catch {
                return
            }
        }
        await settingsStore.flushSettings()
        return taskStore.retryTasks(taskIds, quality)
    }

    return { downloadSingle, batchDownload, retryTask, retryTasksWithQuality }
}
