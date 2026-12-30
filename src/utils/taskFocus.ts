import type { TaskRecord } from '../types'

export function taskFocusId(path: string, value: unknown): string {
    return path === '/task' && typeof value === 'string' ? value : ''
}

export interface TaskFilters {
    keyword: string
    platform: string | null
    quality: string | null
    errorKind: string | null
}

export function filterTasks(
    tasks: TaskRecord[],
    tab: string,
    focusedId: string,
    filters?: TaskFilters,
): TaskRecord[] {
    if (focusedId) return tasks.filter((task) => task.id === focusedId)
    const terms =
        filters?.keyword.trim().toLowerCase().split(/\s+/).filter(Boolean) ?? []
    if (
        tab === 'all' &&
        !terms.length &&
        !filters?.platform &&
        !filters?.quality &&
        !filters?.errorKind
    )
        return tasks
    return tasks.filter((task) => {
        if (tab !== 'all' && task.status !== tab) return false
        if (filters?.platform && task.platform !== filters.platform)
            return false
        if (filters?.quality && task.quality !== filters.quality) return false
        if (
            filters?.errorKind &&
            (task.status !== 'error' ||
                (task.errorKind ?? 'other') !== filters.errorKind)
        )
            return false
        if (!terms.length) return true
        const text = [
            task.songTitle,
            task.artist,
            task.album,
            task.filename,
            task.savePath,
            task.id,
        ]
            .join(' ')
            .toLowerCase()
        return terms.every((term) => text.includes(term))
    })
}
