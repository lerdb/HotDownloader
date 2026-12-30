<template>
    <div class="task-view">
        <n-alert
            v-if="focusedId"
            :type="focusedTask ? 'info' : 'warning'"
            title="监控关联任务"
        >
            <template v-if="focusedTask"
                >正在查看：{{ focusedTask.songTitle }} ·
                {{ focusedId }}</template
            >
            <template v-else-if="taskStore.connectionStatus !== 'connected'"
                >正在等待服务同步任务，请检查连接状态。</template
            >
            <template v-else
                >未找到任务 {{ focusedId }}，任务记录可能已被移除。</template
            >
            <n-button size="small" @click="clearFocus">返回全部任务</n-button>
        </n-alert>
        <TaskTabs v-else v-model:activeTab="activeTab" :counts="tabCounts" />

        <!-- 批量操作栏：按当前标签页显示可用的一键操作 -->
        <div v-if="showToolbar && !focusedId" class="task-toolbar">
            <div v-if="tabCounts.total" class="task-stats task-toolbar-hint">
                <span
                    >全部记录已完成 {{ tabCounts.completed }} 首 ·
                    {{ formatFileSize(taskStore.stats.completedBytes) }}</span
                >
                <template v-if="tabCounts.downloading || tabCounts.waiting">
                    <span v-if="taskStore.queueStatus.paused">队列已暂停</span>
                    <span v-else-if="taskStore.connectionStatus !== 'connected'"
                        >等待同步</span
                    >
                    <template v-else>
                        <span
                            >总速度
                            {{
                                formatSpeed(taskStore.stats.speed) || '—'
                            }}</span
                        >
                        <span v-if="taskStore.stats.unknownSizes"
                            >已知待传
                            {{
                                formatFileSize(taskStore.stats.remainingBytes)
                            }}，另有
                            {{ taskStore.stats.unknownSizes }} 首大小未知</span
                        >
                        <span v-else
                            >待传
                            {{
                                formatFileSize(taskStore.stats.remainingBytes)
                            }}</span
                        >
                        <span v-if="queueEta">预计还需 {{ queueEta }}</span>
                    </template>
                </template>
            </div>
            <div class="task-filters">
                <n-input
                    v-model:value="keyword"
                    type="text"
                    size="small"
                    clearable
                    class="task-search"
                    placeholder="搜索歌曲、歌手、专辑或文件名"
                />
                <n-select
                    v-model:value="platform"
                    size="small"
                    clearable
                    placeholder="音源"
                    :options="platformOptions"
                />
                <n-select
                    v-model:value="quality"
                    size="small"
                    clearable
                    placeholder="音质"
                    :options="qualityOptions"
                />
                <n-select
                    v-if="activeTab === 'all' || activeTab === 'error'"
                    v-model:value="errorKind"
                    size="small"
                    clearable
                    placeholder="失败原因"
                    :options="errorOptions"
                />
                <template v-if="hasFilters">
                    <span class="task-toolbar-hint" role="status"
                        >匹配 {{ filteredTasks.length }} 项</span
                    >
                    <n-button size="small" @click="resetFilters"
                        >重置筛选</n-button
                    >
                </template>
            </div>
            <n-button
                size="small"
                :disabled="clearing"
                @click="
                    handleQueue(
                        taskStore.queueStatus.paused ? 'resume' : 'pause',
                    )
                "
            >
                {{ taskStore.queueStatus.paused ? '恢复队列' : '暂停队列' }}
            </n-button>
            <n-popconfirm
                v-if="!hasFilters && unfinishedTaskCount > 0"
                @positive-click="handleCancelQueue"
            >
                <template #trigger
                    ><n-button size="small" type="warning" :disabled="clearing"
                        >取消全部未完成任务（{{
                            unfinishedTaskCount
                        }}）</n-button
                    ></template
                >
                停止当前批量提交，并取消全部等待、下载、处理、暂停及中断任务；保留磁盘文件。队列保持暂停。
            </n-popconfirm>
            <n-popconfirm
                v-if="
                    !hasFilters && activeTab !== 'all' && filteredTasks.length
                "
                @positive-click="handleClearStatus"
            >
                <template #trigger
                    ><n-button size="small" type="warning" :disabled="clearing"
                        >清除当前状态的全部任务（{{
                            filteredTasks.length
                        }}）</n-button
                    ></template
                >
                停止当前批量提交，并清除当前状态的全部任务记录，范围包含所有分页；保留磁盘文件。取消等待任务后队列保持暂停。
            </n-popconfirm>
            <!-- 中断恢复与错误重试按任务状态分别选择，实际规则交给 Rust。 -->
            <n-button
                v-if="
                    (activeTab === 'error' || activeTab === 'interrupted') &&
                    filteredTasks.length
                "
                size="small"
                type="primary"
                :loading="retryingAll"
                :disabled="retryingAll"
                @click="handleRetryAll"
            >
                {{
                    activeTab === 'interrupted'
                        ? hasFilters
                            ? '恢复匹配任务'
                            : '恢复全部中断任务'
                        : hasFilters
                          ? '重试匹配任务'
                          : '全部重试'
                }}
                （{{ filteredTasks.length }}）
            </n-button>
            <span
                v-if="activeTab === 'error' || activeTab === 'interrupted'"
                class="task-toolbar-hint"
            >
                会依次重新入队，实际同时下载数量由“最大并发数”决定
            </span>

            <!-- 清除所有已下载（已完成）的任务记录 -->
            <n-popconfirm
                v-if="!hasFilters && canClearCompleted"
                :style="{ maxWidth: 'calc(100vw - 32px)' }"
                @positive-click="handleClearCompleted"
            >
                <template #trigger>
                    <n-button
                        size="small"
                        type="warning"
                        :loading="clearing"
                        :disabled="clearing"
                    >
                        清除所有已下载的任务（{{ tabCounts.completed }}）
                    </n-button>
                </template>
                <n-space vertical :size="8" class="task-toolbar-confirm">
                    <span
                        >确定清除
                        {{ tabCounts.completed }} 个已下载的任务记录吗？</span
                    >
                    <n-checkbox v-model:checked="deleteFileForCompleted">
                        同时删除磁盘上已下载的文件（不可恢复）
                    </n-checkbox>
                </n-space>
            </n-popconfirm>

            <!-- 清除所有历史任务（含进行中的任务，会被取消） -->
            <n-popconfirm
                v-if="!hasFilters && canClearAll"
                :style="{ maxWidth: 'calc(100vw - 32px)' }"
                @positive-click="handleClearAll"
            >
                <template #trigger>
                    <n-button
                        size="small"
                        type="error"
                        :loading="clearing"
                        :disabled="clearing"
                    >
                        清除所有历史任务（{{ tabCounts.total }}）
                    </n-button>
                </template>
                <n-space vertical :size="8" class="task-toolbar-confirm">
                    <span
                        >确定清除全部 {{ tabCounts.total }} 个任务记录吗？</span
                    >
                    <span v-if="activeTaskCount > 0" class="task-toolbar-warn">
                        其中
                        {{ activeTaskCount }}
                        个任务正在进行（等待/下载/暂停/处理中），会被一并取消。
                    </span>
                    <n-checkbox v-model:checked="deleteFileForAll">
                        同时删除磁盘上的文件（不可恢复）
                    </n-checkbox>
                </n-space>
            </n-popconfirm>
        </div>

        <TaskTable
            :tasks="pagedTasks"
            :selectedRowKeys="selectedRowKeys"
            @update:selectedRowKeys="selectedRowKeys = $event"
            @action="handleAction"
        />

        <!-- 任务数量可能很大，只渲染当前页，避免一次性创建成千上万个 DOM/组件导致卡死 -->
        <div v-if="filteredTasks.length > pageSize" class="task-pagination">
            <n-pagination
                v-model:page="page"
                :page-size="pageSize"
                :item-count="filteredTasks.length"
                :page-slot="5"
            />
        </div>

        <TaskBatchActions
            :selectedCount="selectedRowKeys.length"
            :waiting-count="selectedWaiting.length"
            @prioritize="prioritize(selectedWaiting)"
            @clear="handleBatchClear"
            @pause="handleSelected('pause')"
            @resume="handleSelected('resume')"
        />
    </div>
</template>

<script setup lang="ts">
import { ref, computed, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { formatFileSize, formatRemaining, formatSpeed } from '../utils/format'
import { filterTasks, taskFocusId } from '../utils/taskFocus'
import { PLATFORMS } from '../config/platforms'
import { errorLabels } from '../components/task/TaskRowActions'
import { openFileLocation } from '../api/fileApi'
import {
    NPagination,
    NSelect,
    NInput,
    NAlert,
    NButton,
    NPopconfirm,
    NCheckbox,
    NSpace,
    useNotification,
} from 'naive-ui'
import { useTaskStore } from '../stores/taskStore'
import { useSettingsStore } from '../stores/settingsStore'
import { useDownloadActions } from '../composables/useDownloadActions'
import TaskTabs from '../components/task/TaskTabs.vue'
import TaskTable from '../components/task/TaskTable.vue'
import TaskBatchActions from '../components/task/TaskBatchActions.vue'
import type {
    TaskAction,
    TaskActionExtra,
} from '../components/task/TaskRowActions'

const taskStore = useTaskStore()
const settingsStore = useSettingsStore()
const { retryTask, retryTasksWithQuality } = useDownloadActions()
const notification = useNotification()
const route = useRoute()
const router = useRouter()
const focusedId = computed(() => taskFocusId(route.path, route.query.taskId))
const focusedTask = computed(() => taskStore.getTask(focusedId.value))
function clearFocus() {
    resetFilters()
    activeTab.value = 'all'
    const query = { ...route.query }
    delete query.taskId
    void router.replace({ path: '/task', query })
}

const activeTab = ref('all')
const selectedRowKeys = ref<string[]>([])
const selectedWaiting = computed(() =>
    selectedRowKeys.value.filter(
        (id) => taskStore.getTask(id)?.status === 'waiting',
    ),
)
const keyword = ref('')
const platform = ref<string | null>(null)
const quality = ref<string | null>(null)
const errorKind = ref<string | null>(null)
const platformOptions = PLATFORMS.map(({ key, label }) => ({
    value: key,
    label,
}))
const qualityOptions = computed(() =>
    Array.from(
        new Set(taskStore.tasks.map((task) => task.quality).filter(Boolean)),
        (value) => ({ label: value, value }),
    ),
)
const errorOptions = Object.entries(errorLabels).map(([value, label]) => ({
    value,
    label: label || '其他错误',
}))
const hasFilters = computed(
    () =>
        !!(
            keyword.value.trim() ||
            platform.value ||
            quality.value ||
            errorKind.value
        ),
)
function resetFilters() {
    keyword.value = ''
    platform.value = quality.value = errorKind.value = null
}

const retryingAll = ref(false)
const clearing = ref(false)
// 两个清除操作各自的“同时删除文件”勾选项，默认不勾选，避免误删磁盘文件
const deleteFileForCompleted = ref(false)
const deleteFileForAll = ref(false)

// 分页：任务列表可能包含上千条记录（尤其是“全部/已完成”），
// 一次渲染全部任务会创建大量组件实例并频繁重渲染，是崩溃与卡顿的主因之一。
const page = ref(1)
const pageSize = ref(50)

const tabCounts = computed(() => taskStore.counts)
const queueEta = computed(() => {
    const { remainingBytes, unknownSizes, speed } = taskStore.stats
    return unknownSizes ? '' : formatRemaining(remainingBytes, speed)
})
const filteredTasks = computed(() => {
    if (focusedId.value) return focusedTask.value ? [focusedTask.value] : []
    return filterTasks(taskStore.tasks, activeTab.value, '', {
        keyword: keyword.value,
        platform: platform.value,
        quality: quality.value,
        errorKind: errorKind.value,
    })
})
watch(
    [focusedId, activeTab, keyword, platform, quality, errorKind],
    () => {
        page.value = 1
        selectedRowKeys.value = []
        deleteFileForCompleted.value = deleteFileForAll.value = false
    },
    { immediate: true },
)

const pagedTasks = computed(() => {
    const start = (page.value - 1) * pageSize.value
    return filteredTasks.value.slice(start, start + pageSize.value)
})

/** 进行中的任务（清空全部历史时会被取消） */
const activeTaskCount = computed(() => {
    const { waiting, downloading, paused, processing } = tabCounts.value
    return waiting + downloading + paused + processing
})
const unfinishedTaskCount = computed(
    () => activeTaskCount.value + tabCounts.value.interrupted,
)

/** “全部 / 已完成”标签页提供批量清除入口 */
const inClearableTab = computed(
    () => activeTab.value === 'all' || activeTab.value === 'completed',
)
const canClearCompleted = computed(
    () => inClearableTab.value && tabCounts.value.completed > 0,
)
const canClearAll = computed(
    () => inClearableTab.value && tabCounts.value.total > 0,
)

const showToolbar = computed(
    () =>
        tabCounts.value.total > 0 ||
        taskStore.queueStatus.paused ||
        hasFilters.value ||
        (activeTab.value === 'error' && tabCounts.value.error > 0) ||
        (activeTab.value === 'interrupted' &&
            tabCounts.value.interrupted > 0) ||
        canClearCompleted.value ||
        canClearAll.value,
)

async function handleQueue(action: 'pause' | 'resume') {
    try {
        const result = await taskStore.controlQueue(action)
        if (result.failed) throw new Error(result.errors.join('；'))
    } catch (error) {
        notification.error({
            title: '队列操作失败',
            description: String(error),
        })
    }
}

async function handleClearStatus() {
    await removeByStatus(
        [activeTab.value as import('../types').TaskRecord['status']],
        '按状态清除',
    )
}

async function handleCancelQueue() {
    await removeByStatus(
        ['waiting', 'downloading', 'processing', 'paused', 'interrupted'],
        '取消队列',
    )
}

async function removeByStatus(
    statuses: import('../types').TaskRecord['status'][],
    title: string,
) {
    clearing.value = true
    try {
        const result = await taskStore.controlTasks({
            action: 'remove',
            statuses: [...statuses],
        })
        selectedRowKeys.value = []
        notification[result.failed ? 'warning' : 'success']({
            title,
            description: `已清除 ${result.succeeded} 个任务记录，${result.failed} 个失败`,
        })
    } catch (error) {
        notification.error({ title: '清除失败', description: String(error) })
    } finally {
        clearing.value = false
    }
}

async function handleSelected(action: 'pause' | 'resume') {
    try {
        const statuses =
            action === 'pause'
                ? ['waiting', 'downloading']
                : ['paused', 'interrupted']
        const taskIds = selectedRowKeys.value.filter((id) => {
            const task = taskStore.getTask(id)
            return task && statuses.includes(task.status)
        })
        const result = await taskStore.controlTasks({ action, taskIds })
        selectedRowKeys.value = []
        if (result.failed) throw new Error(result.errors.join('；'))
    } catch (error) {
        notification.error({
            title: '批量操作失败',
            description: String(error),
        })
    }
}

watch(activeTab, (tab) => {
    if (tab !== 'error' && tab !== 'all') errorKind.value = null
})

// 保留跨页选择，任务状态或音质变化后剔除不再匹配的条目。
watch(filteredTasks, (tasks) => {
    if (!selectedRowKeys.value.length) return
    const visible = new Set(tasks.map((task) => task.id))
    selectedRowKeys.value = selectedRowKeys.value.filter((id) =>
        visible.has(id),
    )
})

async function prioritize(taskIds: string[]) {
    if (!taskIds.length) return
    try {
        const result = await taskStore.controlTasks({
            action: 'prioritize',
            taskIds,
        })
        if (result.succeeded) {
            const moved = new Set(taskIds)
            selectedRowKeys.value = selectedRowKeys.value.filter(
                (id) => !moved.has(id),
            )
        }
        notification[result.failed ? 'warning' : 'success']({
            title: '优先下载',
            description: [
                result.succeeded
                    ? `已将 ${result.succeeded} 个任务移到等待队列前列，现有下载继续进行。`
                    : '',
                ...result.errors,
            ].join(' '),
            duration: 3000,
        })
    } catch (error) {
        notification.error({
            title: '调整下载顺序失败',
            description: String(error),
        })
    }
}

// 任务被删除或筛选结果变少时，纠正越界页码，避免停留在空白页
watch(
    () => filteredTasks.value.length,
    (len) => {
        const maxPage = Math.max(1, Math.ceil(len / pageSize.value))
        if (page.value > maxPage) page.value = maxPage
    },
)

async function handleAction(
    action: TaskAction,
    taskId: string,
    extra?: TaskActionExtra,
) {
    try {
        // 操作统一交给 Rust 命令；列表变化由 task-updated/task-removed 事件回填。
        switch (action) {
            case 'prioritize':
                return prioritize([taskId])
            case 'cancel':
                await taskStore.cancelTask(taskId, extra?.deleteFile === true)
                break
            case 'pause':
                await taskStore.pauseTask(taskId)
                break
            case 'resume':
                // 中断任务恢复会重新读取当前下载设置；先完成待写入的设置变更。
                if (taskStore.getTask(taskId)?.status === 'interrupted') {
                    await settingsStore.flushSettings()
                }
                await taskStore.resumeTask(taskId)
                break
            case 'retry':
                await retryTask(taskId)
                break
            case 'remove': {
                const result = await taskStore.removeTask(
                    taskId,
                    extra?.deleteFile === true,
                )
                if (result.failed) {
                    throw new Error(result.errors.join('；'))
                }
                break
            }
            case 'open-location': {
                const task = taskStore.getTask(taskId)
                if (task?.filePath) {
                    try {
                        await openFileLocation(task.filePath)
                    } catch (e) {
                        console.error('打开文件位置失败:', e)
                    }
                }
                break
            }
        }
        // 命令成功后才清除选中状态；失败时保留以便用户重试。
        selectedRowKeys.value = selectedRowKeys.value.filter(
            (id) => id !== taskId,
        )
    } catch (e: any) {
        notification.error({
            title: '操作失败',
            description: e?.message || String(e),
            duration: 4000,
        })
    }
}

async function handleBatchClear(deleteFile: boolean) {
    const ids = selectedRowKeys.value.slice()
    if (ids.length === 0) {
        return
    }
    try {
        // 批量命令由后端逐个删除并返回准确计数，前端不直接修改持久化记录。
        const result = await taskStore.removeTasks(ids, deleteFile)
        if (result.failed > 0) {
            notification.warning({
                title: '部分任务未清除',
                description: result.errors.join('；').slice(0, 200),
                duration: 4000,
            })
        }
        // 在批量删除流程完成后再清空选中键，避免删除过程中选中状态提前丢失。
        selectedRowKeys.value = []
    } catch (e: any) {
        notification.error({
            title: '清除任务失败',
            description: e?.message || String(e),
            duration: 4000,
        })
    }
}

/** 仅处理当前标签的任务；中断任务由用户明确发起恢复。 */
async function handleRetryAll() {
    if (retryingAll.value) return
    const targetStatus =
        activeTab.value === 'interrupted' ? 'interrupted' : 'error'
    const ids = filteredTasks.value
        .filter((task) => task.status === targetStatus)
        .map((t) => t.id)
    if (ids.length === 0) return

    retryingAll.value = true
    try {
        // 批量重试读取同一份当前设置，先完成防抖写盘。
        await settingsStore.flushSettings()
        const result =
            targetStatus === 'interrupted'
                ? await taskStore.resumeTasks(ids)
                : await retryTasksWithQuality(ids)
        if (!result) return
        const { succeeded, failed } = result
        notification.success({
            title: targetStatus === 'interrupted' ? '批量恢复' : '批量重试',
            description: `已重新入队 ${succeeded} 个任务${failed > 0 ? `，${failed} 个未能入队，请查看任务状态` : ''}`,
            duration: 4000,
        })
    } catch (e: any) {
        console.error('批量重试失败:', e)
        notification.error({
            title: '批量重试失败',
            description: e?.message || String(e),
            duration: 4000,
        })
    } finally {
        retryingAll.value = false
    }
}

/** 清除所有“已下载（已完成）”的任务记录，可选同时删除磁盘文件 */
async function handleClearCompleted() {
    if (clearing.value) return
    const deleteFile = deleteFileForCompleted.value
    deleteFileForCompleted.value = false

    const ids = taskStore.tasks
        .filter((t) => t.status === 'completed')
        .map((t) => t.id)
    if (ids.length === 0) return

    selectedRowKeys.value = []
    clearing.value = true
    try {
        // 成功通知使用后端真实成功数
        const result = await taskStore.removeTasks(ids, deleteFile)
        const fileMessage = deleteFile ? '，并删除对应文件' : ''
        const failedMessage =
            result.failed > 0 ? `，${result.failed} 个失败` : ''
        notification.success({
            title: '已清除',
            description: `已清除 ${result.succeeded} 个已下载的任务记录${fileMessage}${failedMessage}`,
            duration: 4000,
        })
    } finally {
        clearing.value = false
    }
}

/** 清除所有历史任务（含等待/下载/暂停/处理中的任务，会被一并取消） */
async function handleClearAll() {
    if (clearing.value) return
    const deleteFile = deleteFileForAll.value
    deleteFileForAll.value = false

    const ids = taskStore.tasks.map((t) => t.id)
    if (ids.length === 0) return

    selectedRowKeys.value = []
    clearing.value = true
    try {
        // 成功通知使用后端真实成功数
        const result = await taskStore.removeTasks(ids, deleteFile)
        const fileMessage = deleteFile ? '，并删除对应文件' : ''
        const failedMessage =
            result.failed > 0 ? `，${result.failed} 个失败` : ''
        notification.success({
            title: '已清除',
            description: `已清除全部 ${result.succeeded} 个任务记录${fileMessage}${failedMessage}`,
            duration: 4000,
        })
    } finally {
        clearing.value = false
    }
}
</script>

<style scoped>
.task-view {
    display: flex;
    flex-direction: column;
    min-height: 100%;
    min-width: 0;
}

.task-pagination {
    display: flex;
    justify-content: center;
    padding: 16px 0 0;
    flex-shrink: 0;
}

.task-toolbar {
    display: flex;
    align-items: center;
    gap: 8px 12px;
    padding: 12px;
    margin-bottom: 12px;
    flex-wrap: wrap;
    background: var(--bg-sidebar);
    border: 1px solid var(--border-color);
    border-radius: 8px;
}

.task-stats {
    display: flex;
    flex: 1 0 100%;
    gap: 4px 16px;
    flex-wrap: wrap;
    font-variant-numeric: tabular-nums;
}

.task-filters {
    display: flex;
    flex: 1 0 100%;
    min-width: 0;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
}

.task-filters .task-search {
    flex: 2 1 240px;
    min-width: 0;
}

.task-filters .n-select {
    flex: 1 1 112px;
    min-width: 0;
}

.task-toolbar-hint {
    font-size: 12px;
    color: var(--color-text-secondary);
    overflow-wrap: anywhere;
}

.task-toolbar-confirm {
    max-width: 320px;
}

.task-toolbar-warn {
    font-size: 12px;
    color: var(--n-warning-color, #f0a020);
}

@media (max-width: 767px) {
    .task-filters .task-search {
        flex-basis: 100%;
    }

    .task-filters .n-select {
        flex-basis: 120px;
    }

    .task-filters :deep(.n-base-selection),
    .task-filters :deep(.n-input-wrapper) {
        min-height: 36px;
    }

    .task-toolbar {
        align-items: stretch;
    }

    .task-toolbar > .n-button {
        min-height: 44px;
        flex: 1 1 auto;
    }

    .task-toolbar-hint {
        flex-basis: 100%;
    }
}
</style>
