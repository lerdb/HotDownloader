<template>
    <div class="playlist-detail">
        <n-button class="back-button" @click="emit('back')">
            {{ backLabel }}
        </n-button>

        <div v-if="loading" class="loading-wrapper">
            <n-spin size="medium" />
        </div>
        <n-alert v-else-if="error" type="error" title="加载歌单失败">
            {{ error }}
            <n-button v-if="retryable" @click="emit('retry')">重试</n-button>
        </n-alert>
        <template v-else-if="playlist">
            <div class="playlist-info">
                <img
                    v-if="playlist.coverUrl"
                    :src="playlist.coverUrl"
                    class="playlist-cover"
                    alt="歌单封面"
                />
                <div class="playlist-details">
                    <div class="playlist-name">{{ playlist.name }}</div>
                    <div v-if="playlist.creator" class="playlist-creator">
                        创建者：{{ playlist.creator }}
                    </div>
                    <div class="playlist-meta">
                        歌曲数：{{ playlist.songCount }} · 播放量：{{
                            formatPlayCount(playlist.playCount)
                        }}
                    </div>
                    <n-button
                        v-if="canMonitor"
                        class="monitor-button"
                        @click="emit('monitor')"
                    >
                        添加歌单监控
                    </n-button>
                </div>
            </div>

            <SearchResultList
                :songs="songs"
                :selected-ids="selectedIds"
                :has-more="hasMore"
                :loading-more="loadingMore"
                :selecting-all="selectingAll"
                :select-all="selectAll"
                @update:selected-ids="emit('update:selectedIds', $event)"
                @load-more="emit('load-more')"
                @download="emit('download', $event)"
                @click-artist="
                    (platform, artist) => emit('click-artist', platform, artist)
                "
                @click-album="emit('click-album', $event)"
            >
                <template #empty>
                    <n-empty description="该歌单暂无可用歌曲" />
                </template>
            </SearchResultList>
            <n-alert v-if="pageError" type="error" title="加载后续歌曲失败">
                {{ pageError }}
            </n-alert>
            <BatchDownloadBar
                v-if="selectedIds.length && !selectingAll"
                :selected-count="selectedIds.length"
                @batch-download="emit('batch-download')"
            />
        </template>
    </div>
</template>

<script setup lang="ts">
import { NAlert, NButton, NEmpty, NSpin } from 'naive-ui'
import SearchResultList from '../search/SearchResultList.vue'
import BatchDownloadBar from '../search/BatchDownloadBar.vue'
import type { ArtistReference, PlaylistInfo, SongInfo } from '../../types'
import { formatPlayCount } from '../../utils/format'

defineProps<{
    backLabel: string
    loading: boolean
    error: string
    retryable: boolean
    playlist: PlaylistInfo | null
    songs: SongInfo[]
    selectedIds: string[]
    hasMore: boolean
    loadingMore: boolean
    pageError: string
    selectingAll: boolean
    selectAll: (checked: boolean) => void
    canMonitor?: boolean
}>()

const emit = defineEmits<{
    (e: 'back'): void
    (e: 'monitor'): void
    (e: 'retry'): void
    (e: 'update:selectedIds', ids: string[]): void
    (e: 'load-more'): void
    (e: 'download', song: SongInfo): void
    (e: 'click-artist', platform: string, artist: ArtistReference): void
    (e: 'click-album', song: SongInfo): void
    (e: 'batch-download'): void
}>()
</script>

<style scoped>
.playlist-detail {
    display: flex;
    flex-direction: column;
    gap: 16px;
    min-width: 0;
}

.back-button {
    align-self: flex-start;
}

.loading-wrapper {
    display: flex;
    justify-content: center;
    padding: 40px 0;
}

.playlist-info {
    display: flex;
    gap: 16px;
    align-items: center;
    padding: 16px;
    background-color: var(--bg-sidebar);
    border: 1px solid var(--border-color);
    border-radius: 8px;
}

.playlist-cover {
    width: 80px;
    height: 80px;
    border-radius: 8px;
    object-fit: cover;
    flex-shrink: 0;
}

.playlist-details {
    flex: 1;
    min-width: 0;
    overflow-wrap: anywhere;
}

.playlist-name {
    font-size: 18px;
    font-weight: 600;
    margin-bottom: 8px;
}

.playlist-creator {
    color: var(--color-text-secondary);
    font-size: 14px;
}

.playlist-meta {
    color: var(--color-text-secondary);
    font-size: 13px;
    margin-top: 4px;
}

.monitor-button {
    margin-top: 12px;
}

@media (max-width: 767px) {
    .playlist-info {
        align-items: flex-start;
        gap: 12px;
        padding: 12px;
    }

    .playlist-cover {
        width: 64px;
        height: 64px;
    }
}
</style>
