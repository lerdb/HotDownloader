import { onScopeDispose, ref } from 'vue'
import type { SongInfo } from '../types'
import { usePagedList } from './usePagedList'

const PAGE_SIZE = 30

interface TrackPage<T> {
    songs: SongInfo[]
    total: number
    metadata?: T
    has_more?: boolean
}

export function useTrackCollection<T = never>() {
    const pages = usePagedList<SongInfo, T>((song) => song.mid)
    const selectedIds = ref<string[]>([])
    const selectingAll = ref(false)
    let generation = 0

    function reset() {
        generation++
        pages.reset()
        selectedIds.value = []
        selectingAll.value = false
    }

    function start(fetchPage: (page: number) => Promise<TrackPage<T>>) {
        reset()
        let completeResult: TrackPage<T> | undefined
        return pages.start(async (page) => {
            const result = completeResult ?? (await fetchPage(page))
            const { metadata, songs, total } = result
            if (typeof result.has_more === 'boolean') {
                return {
                    metadata,
                    items: songs,
                    total,
                    hasMore: result.has_more,
                }
            }

            // 兼容整表接口。保留响应并分批展示，后续批次复用同一份数据。
            completeResult = result
            // 全选时一次接收剩余曲目，避免逐页复制已经加载的数组。
            const start = (page - 1) * PAGE_SIZE
            const end = selectingAll.value ? songs.length : start + PAGE_SIZE
            return {
                metadata,
                items: songs.slice(start, end),
                total,
                hasMore: end < songs.length,
            }
        })
    }

    async function loadAndSelectAll() {
        if (selectingAll.value || pages.loading.value) return
        const request = generation
        selectingAll.value = pages.hasMore.value
        try {
            while (request === generation && pages.hasMore.value) {
                await pages.loadMore()
                if (pages.error.value) return
            }
            if (request === generation) {
                selectedIds.value = pages.items.value.map((song) => song.mid)
            }
        } finally {
            if (request === generation) selectingAll.value = false
        }
    }

    // 销毁详情时使在途响应失效，并停止请求后续曲目。
    onScopeDispose(reset, true)

    return {
        ...pages,
        start,
        reset,
        selectedIds,
        selectingAll,
        loadAndSelectAll,
    }
}
