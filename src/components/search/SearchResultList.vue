<template>
    <div class="search-result-list">
        <template v-if="songs.length > 0">
            <div class="list-header">
                <n-checkbox
                    :checked="isAllSelected"
                    :indeterminate="isIndeterminate"
                    :disabled="
                        selectingAll || (selectAll != null && loadingMore)
                    "
                    @update:checked="toggleAll"
                >
                    {{ selectingAll ? '正在加载全部曲目…' : '全选' }}
                </n-checkbox>
                <span class="count-text"
                    >已选 {{ selectedIds.length }} / {{ songs.length }} 首</span
                >
            </div>

            <div class="song-items">
                <SongItem
                    v-for="song in songs"
                    :key="song.mid"
                    :song="song"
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
        </template>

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

        <LoadMoreButton
            v-if="hasMore"
            :loading="loadingMore"
            :disabled="loadingMore || selectingAll"
            @click="$emit('load-more')"
        />
    </div>
</template>

<script setup lang="ts">
import { computed } from 'vue'
import { NCheckbox, NEmpty, NButton } from 'naive-ui'
import type { ArtistReference, SongInfo } from '../../types'
import SongItem from './SongItem.vue'
import LoadMoreButton from './LoadMoreButton.vue'

// hasMore/loadingMore 由父组件 SearchView 传入，控制分页加载按钮显示与加载状态
const props = withDefaults(
    defineProps<{
        songs: SongInfo[]
        selectedIds: string[]
        hasMore?: boolean
        loadingMore?: boolean
        selectAll?: (checked: boolean) => void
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

const selectedIdSet = computed(() => new Set(props.selectedIds))

const isAllSelected = computed(
    () =>
        props.songs.length > 0 &&
        props.selectedIds.length === props.songs.length &&
        !(props.selectAll && props.hasMore),
)

const isIndeterminate = computed(
    () => props.selectedIds.length > 0 && !isAllSelected.value,
)

function toggleAll(checked: boolean) {
    if (props.selectAll) {
        props.selectAll(checked)
        return
    }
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

.song-items {
    display: flex;
    flex-direction: column;
    gap: 10px;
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
