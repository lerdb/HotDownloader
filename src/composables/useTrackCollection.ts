import { ref } from 'vue'
import type { SongInfo } from '../types'
import { usePagedList } from './usePagedList'

const PAGE_SIZE = 30

export function useTrackCollection<T extends { songCount: number }>() {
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

    function start(
        fetchPage: (page: number) => Promise<{
            metadata: T
            songs: SongInfo[]
            has_more?: boolean
        }>,
    ) {
        reset()
        let completeResult: { metadata: T; songs: SongInfo[] } | undefined
        return pages.start(async (page) => {
            const result = completeResult ?? (await fetchPage(page))
            const { metadata, songs } = result
            if ('has_more' in result && typeof result.has_more === 'boolean') {
                return {
                    metadata,
                    items: songs,
                    total: metadata.songCount,
                    hasMore: result.has_more,
                }
            }

            // 兼容整表接口。保留响应并分批展示，后续批次复用同一份数据。
            completeResult = result
            const end = page * PAGE_SIZE
            return {
                metadata,
                items: songs.slice(end - PAGE_SIZE, end),
                total: metadata.songCount,
                hasMore: end < songs.length,
            }
        })
    }

    async function toggleAll(checked: boolean) {
        if (selectingAll.value || pages.loading.value) return
        if (!checked) {
            selectedIds.value = []
            return
        }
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

    return { ...pages, start, reset, selectedIds, selectingAll, toggleAll }
}
