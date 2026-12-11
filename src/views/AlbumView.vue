<template>
    <div class="album-view">
        <n-button @click="goBack">{{ backLabel }}</n-button>
        <div v-if="loading && !loaded" class="loading">
            <n-spin size="medium" description="正在获取专辑歌曲…" />
        </div>
        <n-alert v-else-if="error && !loaded" type="error" title="获取专辑失败">
            {{ error }}
            <n-button @click="loadAlbum">重试</n-button>
        </n-alert>
        <template v-else-if="album">
            <div class="album-header">
                <img
                    v-if="album.coverUrl"
                    :src="album.coverUrl"
                    alt="专辑封面"
                />
                <div class="album-info">
                    <h2>{{ album.name || '专辑' }}</h2>
                    <p>
                        <ArtistNames
                            :platform="platform"
                            :artists="album.artists"
                            :fallback="album.artist"
                            @click-artist="openRelatedArtist"
                        />
                    </p>
                    <p>
                        {{ album.songCount }} 首<span v-if="album.publishDate">
                            · {{ album.publishDate }}</span
                        >
                    </p>
                </div>
            </div>
            <SearchResultList
                :songs="songs"
                v-model:selectedIds="selectedIds"
                :has-more="hasMore"
                :loading-more="loading"
                :selecting-all="selectingAll"
                :select-all="toggleAll"
                @load-more="loadMore"
                @download="downloadSingle"
                @click-artist="openRelatedArtist"
                @click-album="openSongAlbum"
            >
                <template #empty>
                    <n-empty description="该专辑暂无可用歌曲" />
                </template>
            </SearchResultList>
            <n-alert v-if="error" type="error" title="加载后续歌曲失败">
                {{ error }}
            </n-alert>
            <BatchDownloadBar
                v-if="selectedIds.length && !selectingAll"
                :selected-count="selectedIds.length"
                @batch-download="downloadSelected"
            />
        </template>
    </div>
</template>

<script setup lang="ts">
import { onMounted } from 'vue'
import { useRoute } from 'vue-router'
import { NButton, NSpin, NAlert, NEmpty } from 'naive-ui'
import type { AlbumInfo } from '../types'
import { fetchAlbumSongs } from '../api/musicApi'
import { useDownloadActions } from '../composables/useDownloadActions'
import { useTrackCollection } from '../composables/useTrackCollection'
import SearchResultList from '../components/search/SearchResultList.vue'
import BatchDownloadBar from '../components/search/BatchDownloadBar.vue'
import ArtistNames from '../components/search/ArtistNames.vue'
import { useMusicNavigation } from '../composables/useMusicNavigation'

const route = useRoute()
const { openRelatedArtist, openSongAlbum, goBack, backLabel } =
    useMusicNavigation()
const query = { ...route.query }
const platform = typeof query.platform === 'string' ? query.platform : ''
const {
    metadata: album,
    items: songs,
    selectedIds,
    loading,
    loaded,
    error,
    hasMore,
    selectingAll,
    toggleAll,
    start,
    loadMore,
} = useTrackCollection<AlbumInfo>()
const { downloadSingle, batchDownload } = useDownloadActions()
function loadAlbum() {
    return start(async (page) => {
        if (typeof query.platform !== 'string' || typeof query.id !== 'string')
            throw new Error('缺少专辑信息，请返回搜索重新选择')
        const result = await fetchAlbumSongs(query.platform, query.id, page)
        return {
            ...result,
            metadata: {
                ...result.album,
                name:
                    result.album.name ||
                    (typeof query.name === 'string' ? query.name : ''),
                artist:
                    result.album.artist ||
                    (typeof query.artist === 'string' ? query.artist : ''),
                publishDate:
                    result.album.publishDate ||
                    (typeof query.date === 'string' ? query.date : ''),
            },
        }
    })
}

onMounted(loadAlbum)

function downloadSelected() {
    const selected = new Set(selectedIds.value)
    batchDownload(songs.value.filter((song) => selected.has(song.mid)))
}
</script>

<style scoped>
.album-view {
    display: flex;
    flex-direction: column;
    gap: 20px;
    min-width: 0;
}

.album-view > .n-button {
    align-self: flex-start;
}

.loading {
    display: flex;
    justify-content: center;
    padding: 48px 0;
}

.album-header {
    display: flex;
    align-items: center;
    gap: 20px;
}

.album-header img {
    width: 120px;
    height: 120px;
    flex-shrink: 0;
    object-fit: cover;
    border-radius: 10px;
}

.album-info {
    min-width: 0;
    overflow-wrap: anywhere;
}

.album-info h2 {
    margin: 0 0 8px;
}

.album-info p {
    margin: 4px 0;
    color: var(--color-text-secondary);
}

@media (max-width: 480px) {
    .album-header {
        gap: 12px;
    }

    .album-header img {
        width: 80px;
        height: 80px;
    }
}
</style>
