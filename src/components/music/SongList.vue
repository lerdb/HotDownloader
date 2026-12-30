<template>
    <div class="song-list">
        <div v-if="songs.length > 0 || showLoadAll" class="list-header">
            <n-checkbox
                v-if="songs.length > 0"
                :checked="isAllSelected"
                :indeterminate="isIndeterminate"
                :disabled="selectingAll"
                @update:checked="toggleLoadedSelection"
            >
                {{ loadAndSelectAll && !hasMore ? '全选' : '全选已加载' }}
            </n-checkbox>
            <n-button
                v-if="showLoadAll"
                size="small"
                :loading="selectingAll"
                :disabled="loadingMore || selectingAll"
                @click="loadAndSelectAll?.()"
            >
                {{ selectingAll ? '正在加载全部曲目…' : '加载全部并全选' }}
            </n-button>
            <span class="count-text"
                >已选 {{ selectedIds.length }} / {{ songs.length }} 首</span
            >
        </div>

        <div v-if="songs.length > 0" class="song-items">
            <div
                v-for="block in blocks"
                :key="block.index"
                v-song-block="block.index"
                class="song-block"
                :style="{ height: block.height }"
                @focusin="focused = block.index"
                @focusout="focused = undefined"
            >
                <SongItem
                    v-for="song in block.songs"
                    :key="song.mid"
                    :song="song"
                    :playback-queue="songs"
                    :selected="selectedIdSet.has(song.mid)"
                    :selection-disabled="selectingAll"
                    @toggle-select="(val) => toggleSelect(song.mid, val)"
                    @download="(song) => $emit('download', song)"
                    @click-artist="
                        (platform, artist) =>
                            $emit('click-artist', platform, artist)
                    "
                    @click-album="(song) => $emit('click-album', song)"
                />
            </div>
        </div>

        <slot v-else-if="!hasMore" name="empty">
            <div class="empty-result">
                <n-empty description="暂无搜索结果" />
                <div class="retry-wrapper">
                    <n-button type="primary" @click="$emit('retry')"
                        >重试</n-button
                    >
                </div>
            </div>
        </slot>

        <n-alert
            v-if="pageError"
            class="page-error"
            type="error"
            title="加载后续歌曲失败"
        >
            {{ pageError }}
        </n-alert>
        <LoadMoreButton
            v-if="hasMore"
            :loading="loadingMore"
            :disabled="loadingMore || selectingAll"
            @click="$emit('load-more')"
        />
    </div>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue'
import { NAlert, NCheckbox, NEmpty, NButton } from 'naive-ui'
import type { ArtistReference, SongInfo } from '../../types'
import { useSongWindow } from '../../composables/useSongWindow'
import SongItem from './SongItem.vue'
import LoadMoreButton from './LoadMoreButton.vue'

const props = withDefaults(
    defineProps<{
        songs: SongInfo[]
        selectedIds: string[]
        hasMore?: boolean
        loadingMore?: boolean
        pageError?: string
        loadAndSelectAll?: () => void
        selectingAll?: boolean
    }>(),
    {
        hasMore: false,
        loadingMore: false,
        selectingAll: false,
    },
)

const emit = defineEmits<{
    (e: 'update:selectedIds', ids: string[]): void
    (e: 'download', song: SongInfo): void
    (e: 'click-artist', platform: string, artist: ArtistReference): void
    (e: 'click-album', song: SongInfo): void
    (e: 'retry'): void // 新增重试事件
    (e: 'load-more'): void // 新增分页加载更多事件
}>()

const { blocks, focused, vSongBlock } = useSongWindow(() => props.songs)
const selectedIdSet = computed(() => new Set(props.selectedIds))
const loadedSelectionRequested = ref(false)
const showLoadAll = computed(
    () =>
        props.loadAndSelectAll != null &&
        (props.selectingAll ||
            (props.hasMore && loadedSelectionRequested.value)),
)

const isAllSelected = computed(
    () =>
        props.songs.length > 0 &&
        props.selectedIds.length === props.songs.length,
)

const isIndeterminate = computed(
    () => props.selectedIds.length > 0 && !isAllSelected.value,
)

function toggleLoadedSelection(checked: boolean) {
    loadedSelectionRequested.value = checked
    if (checked) {
        emit(
            'update:selectedIds',
            props.songs.map((s) => s.mid),
        )
    } else {
        emit('update:selectedIds', [])
    }
}

function toggleSelect(songMid: string, selected: boolean) {
    let newIds: string[]
    if (selected) {
        newIds = [...props.selectedIds, songMid]
    } else {
        loadedSelectionRequested.value = false
        newIds = props.selectedIds.filter((id) => id !== songMid)
    }
    emit('update:selectedIds', newIds)
}
</script>

<style scoped>
.list-header {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 12px;
    margin-bottom: 12px;
}

.count-text {
    font-size: 13px;
    color: var(--color-text-secondary);
}

.song-items,
.song-block {
    display: flex;
    flex-direction: column;
    gap: 10px;
}

.page-error {
    margin-top: 12px;
}

.empty-result {
    display: flex;
    flex-direction: column;
    align-items: center;
    padding: 40px 0;
}

.retry-wrapper {
    margin-top: 16px;
    text-align: center;
}
</style>
