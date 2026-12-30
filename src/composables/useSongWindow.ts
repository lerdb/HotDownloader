import {
    computed,
    onActivated,
    onBeforeUnmount,
    onDeactivated,
    onMounted,
    ref,
    shallowReactive,
    type ObjectDirective,
} from 'vue'
import type { SongInfo } from '../types'

const BLOCK_SIZE = 10
const VIRTUAL_THRESHOLD = 100
const ESTIMATED_ROW_HEIGHT = 120
const GAP = 10

/** 沿用页面的滚动容器，按组保留占位高度，兼容专辑行和多行音质标签。 */
export function useSongWindow(songs: () => SongInfo[]) {
    const elements = new Map<HTMLElement, number>()
    const visible = shallowReactive(new Set<number>())
    const heights = new Map<number, { rows: number; height: number }>()
    const focused = ref<number>()
    const supported = typeof IntersectionObserver !== 'undefined'
    let observer: IntersectionObserver | undefined

    const blocks = computed(() => {
        const rows = songs()
        const virtual = supported && rows.length > VIRTUAL_THRESHOLD
        return Array.from(
            { length: Math.ceil(rows.length / BLOCK_SIZE) },
            (_, index) => {
                const start = index * BLOCK_SIZE
                const end = Math.min(start + BLOCK_SIZE, rows.length)
                const render =
                    !virtual || visible.has(index) || focused.value === index
                // 追加分页可能填满原来的末组，旧行数测出的高度不能继续使用。
                const count = end - start
                const measured = heights.get(index)
                const height =
                    measured?.rows === count
                        ? measured.height
                        : count * (ESTIMATED_ROW_HEIGHT + GAP) - GAP
                return {
                    index,
                    songs: render ? rows.slice(start, end) : [],
                    height: render ? undefined : `${height}px`,
                }
            },
        )
    })

    function connect() {
        if (!supported || observer || !elements.size) return
        const first = elements.keys().next().value
        observer = new IntersectionObserver(
            (entries, source) => {
                if (source !== observer) return
                for (const entry of entries) {
                    const index = elements.get(entry.target as HTMLElement)
                    if (index === undefined) continue
                    if (entry.isIntersecting) {
                        visible.add(index)
                    } else {
                        const rows = entry.target.childElementCount
                        if (rows > 0 && entry.boundingClientRect.height > 0) {
                            heights.set(index, {
                                rows,
                                height: entry.boundingClientRect.height,
                            })
                        }
                        visible.delete(index)
                    }
                }
            },
            { root: first?.closest('.main-content'), rootMargin: '600px 0px' },
        )
        for (const element of elements.keys()) observer.observe(element)
    }

    function disconnect() {
        observer?.disconnect()
        observer = undefined
    }

    const vSongBlock: ObjectDirective<HTMLElement, number> = {
        mounted(element, { value }) {
            elements.set(element, value)
            if (value === 0) visible.add(value)
            if (observer) observer.observe(element)
            else if (element.isConnected) connect()
        },
        unmounted(element, { value }) {
            observer?.unobserve(element)
            elements.delete(element)
            visible.delete(value)
            heights.delete(value)
            if (focused.value === value) focused.value = undefined
        },
    }

    onMounted(connect)
    onActivated(connect)
    onDeactivated(disconnect)
    onBeforeUnmount(disconnect)
    return { blocks, focused, vSongBlock }
}
