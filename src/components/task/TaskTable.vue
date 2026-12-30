<template>
    <MobileTaskList
        v-if="isMobile"
        :tasks="tasks"
        :selected-row-keys="selectedRowKeys"
        :is-android="isAndroid"
        @update:selected-row-keys="
            (keys) => emit('update:selectedRowKeys', keys)
        "
        @action="
            (action, taskId, extra) => emit('action', action, taskId, extra)
        "
    />
    <n-data-table
        v-else
        class="task-table"
        :columns="columns"
        :data="tasks"
        :row-key="(row: TaskRecord) => row.id"
        :scroll-x="1080"
        table-layout="fixed"
        :checked-row-keys="selectedRowKeys"
        @update:checked-row-keys="handleCheckedRowKeys"
    />
</template>

<script setup lang="ts">
import { h, ref, onMounted, computed } from 'vue'
import { NDataTable, NTag, NProgress, NSpace, NEllipsis } from 'naive-ui'
import type { DataTableColumn, DataTableRowKey, TagProps } from 'naive-ui'
import type { TaskRecord } from '../../types'
import { taskTransferText } from '../../utils/format'
import { renderActions, taskErrorText } from './TaskRowActions'
import type { TaskAction, TaskActionExtra } from './TaskRowActions'
import MobileTaskList from './MobileTaskList.vue'
import { useNarrowLayout } from '../../composables/useNarrowLayout'
import { getRuntimePlatform } from '../../api/runtimeApi'

// 使用 ref 存储 Android 状态，替代原先的同步 UA 判断
// 原生平台信息由 API 层提供，在 onMounted 中异步获取并更新。
const isAndroid = ref(false)

// 响应式检测移动端：与导航共用断点，监听由 composable 随组件释放
const isMobile = useNarrowLayout()

onMounted(async () => {
    // 异步获取当前平台，设置 isAndroid
    try {
        const currentPlatform = await getRuntimePlatform()
        // Web 文件位于服务器，和 Android SAF 一样展示路径但不显示本机“打开位置”。
        isAndroid.value =
            currentPlatform === 'android' || currentPlatform === 'web'
    } catch (error) {
        console.warn('获取平台信息失败，默认按非 Android 处理', error)
        isAndroid.value = false
    }
})

const props = defineProps<{
    tasks: TaskRecord[]
    selectedRowKeys: string[]
}>()

const emit = defineEmits<{
    (e: 'update:selectedRowKeys', keys: string[]): void
    // 增加第三个参数 extra，用于传递删除文件标志等
    (
        e: 'action',
        action: TaskAction,
        taskId: string,
        extra?: TaskActionExtra,
    ): void
}>()

function handleCheckedRowKeys(keys: DataTableRowKey[]) {
    emit('update:selectedRowKeys', keys.map(String))
}

/**
 * 渲染进度列
 */
function renderProgress(row: TaskRecord) {
    const percent =
        row.fileSize > 0
            ? Math.min(100, Math.round((row.downloaded / row.fileSize) * 100))
            : 0

    // 已完成或处理中状态：显示100%
    if (row.status === 'completed' || row.status === 'processing') {
        return '100%'
    }

    // 中断状态由 Rust 在重启恢复时写入，恢复动作由用户主动发起。
    if (row.status === 'interrupted') {
        return '上次运行中断，等待恢复'
    }

    // 错误状态显示错误信息
    if (row.status === 'error') {
        return taskErrorText(row)
    }

    // 等待中
    if (row.status === 'waiting') {
        return '-'
    }

    // 下载中或暂停：显示进度条和速度
    const children = [
        h(NProgress, {
            percentage: percent,
            indicatorTextPlacement: 'inside',
            height: 20,
        }),
    ]

    const transfer = taskTransferText(row)
    if (transfer) {
        children.push(h('div', { class: 'task-speed' }, transfer))
    }

    return h('div', null, children)
}

// Android 文件路径列依赖异步平台检测，列定义必须是计算属性才能随检测结果更新。
const columns = computed<DataTableColumn<TaskRecord>[]>(() => [
    {
        type: 'selection',
        disabled: (row: TaskRecord) => row.status === 'downloading',
    },
    {
        title: '歌曲信息',
        key: 'song',
        minWidth: 200, // 确保最小列宽，防止被压缩
        render(row: TaskRecord) {
            return h('div', { class: 'song-info' }, [
                h('span', { class: 'song-title' }, row.songTitle || '未知歌曲'),
                h('span', { class: 'song-separator' }, ' - '),
                h('span', { class: 'song-artist' }, row.artist || '未知歌手'),
            ])
        },
    },
    {
        title: '音质',
        key: 'quality',
        width: 100,
        render(row: TaskRecord) {
            return row.quality
        },
    },
    {
        title: '状态',
        key: 'status',
        width: 100,
        render(row: TaskRecord) {
            const statusMap: Record<
                string,
                { type: TagProps['type']; label: string }
            > = {
                waiting: { type: 'info', label: '等待中' },
                downloading: { type: 'info', label: '下载中' },
                paused: { type: 'warning', label: '暂停' },
                completed: { type: 'success', label: '已完成' },
                error: { type: 'error', label: '错误' },
                processing: { type: 'info', label: '处理中' },
                interrupted: { type: 'warning', label: '已中断' },
            }
            const s = statusMap[row.status] || {
                type: 'default' as const,
                label: row.status,
            }
            return h(NTag, { type: s.type, size: 'small' }, () => s.label)
        },
    },
    {
        title: '进度',
        key: 'progress',
        width: 200,
        render(row: TaskRecord) {
            return renderProgress(row)
        },
    },
    // Android 和 Web 无法使用桌面文件管理器，因此直接展示文件路径。
    ...(isAndroid.value
        ? [
              {
                  title: '文件路径',
                  key: 'filePath',
                  minWidth: 200,
                  render(row: TaskRecord) {
                      const fullPath = row.filePath || '-'
                      return h(
                          NEllipsis,
                          {
                              style: {
                                  fontSize: '12px',
                                  maxWidth: '300px',
                              },
                              expandTrigger: 'click',
                              lineClamp: 1,
                              tooltip: false, // 禁用 tooltip，改用点击展开
                          },
                          () => fullPath,
                      )
                  },
              },
          ]
        : []),
    {
        title: '操作',
        key: 'actions',
        width: 200,
        render(row: TaskRecord) {
            return h(NSpace, { justify: 'center' }, () =>
                renderActions(row, {
                    // 显式传递第三个参数，确保 extra 不被丢弃
                    emit: (
                        action: TaskAction,
                        taskId: string,
                        extra?: TaskActionExtra,
                    ) => {
                        emit('action', action, taskId, extra)
                    },
                    isAndroid: isAndroid.value,
                }),
            )
        },
    },
])
</script>

<style scoped>
.task-table {
    min-width: 0;
    flex-shrink: 0;
}

/* 固定列布局配合表格内部横向滚动，长内容在单元格内换行或省略 */
.task-table :deep(.n-data-table-td) {
    overflow-wrap: anywhere;
}

.task-table :deep(.task-speed) {
    font-size: 12px;
    color: var(--color-text-secondary);
    margin-top: 4px;
}

/* 列内容由表格的 render 回调创建，使用 deep 将样式限定在当前表格内 */
.task-table :deep(.song-info) {
    display: flex;
    flex-direction: row;
    align-items: baseline;
    flex-wrap: nowrap;
    /* 改为 nowrap，禁止换行 */
    min-width: 0;
    /* 允许自身收缩 */
}

.task-table :deep(.song-title) {
    font-weight: 500;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    flex-shrink: 1;
    /* 允许收缩 */
    min-width: 0;
    /* 允许收缩 */
}

.task-table :deep(.song-separator) {
    margin: 0 4px;
    color: var(--color-text-secondary);
    font-size: 12px;
    flex-shrink: 0;
    /* 分隔符不收缩 */
}

.task-table :deep(.song-artist) {
    font-size: 12px;
    color: var(--color-text-secondary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    flex-shrink: 1;
    /* 允许收缩 */
    min-width: 0;
    /* 允许收缩 */
}
</style>
