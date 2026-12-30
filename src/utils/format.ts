import type { TaskRecord } from '../types'

/**
 * 格式化播放量显示。
 * 规则：
 * - >= 1亿：显示为 X.X亿（保留一位小数）
 * - >= 1万：显示为 X.X万（保留一位小数）
 * - < 1万：直接显示数字
 *
 * @param count 播放量数值
 * @returns 格式化后的字符串
 */
export function formatPlayCount(count: number): string {
    if (count >= 100000000) {
        return (count / 100000000).toFixed(1) + '亿'
    } else if (count >= 10000) {
        return (count / 10000).toFixed(1) + '万'
    }
    return count.toString()
}

/** 将 QQ 音乐接口的 Unix 秒级时间戳转换为本地日期时间。 */
export function formatUnixTime(seconds: number): string {
    if (!Number.isFinite(seconds) || seconds <= 0) return ''
    return new Date(seconds * 1000).toLocaleString('zh-CN', { hour12: false })
}

/**
 * 格式化速度 (bytes/s) 为人类可读字符串。
 * 规则：
 * - 0 返回空字符串
 * - 根据数值大小自动选择 B/s、KB/s、MB/s、GB/s 单位
 * - 保留一位小数
 *
 * @param bytesPerSec 速度（字节/秒）
 * @returns 格式化后的字符串
 */
export function formatSpeed(bytesPerSec: number): string {
    if (bytesPerSec === 0) return ''
    const units = ['B/s', 'KB/s', 'MB/s', 'GB/s']
    let unitIndex = 0
    let value = bytesPerSec
    while (value >= 1024 && unitIndex < units.length - 1) {
        value /= 1024
        unitIndex++
    }
    return `${value.toFixed(1)} ${units[unitIndex]}`
}

/**
 * 将字节大小格式化为人类可读字符串。
 * 规则：
 * - 0 显示 "0 B"
 * - 根据数值大小自动选择 B、KB、MB、GB、TB 单位
 * - 保留两位小数
 *
 * @param bytes 字节数
 * @returns 格式化后的字符串
 */
export function formatFileSize(bytes: number): string {
    if (bytes === 0) return '0 B'
    const units = ['B', 'KB', 'MB', 'GB', 'TB']
    const i = Math.min(
        units.length - 1,
        Math.floor(Math.log(bytes) / Math.log(1024)),
    )
    const value = bytes / Math.pow(1024, i)
    return `${value.toFixed(2)} ${units[i]}`
}

/** 使用下载核心已平滑的字节速度，只估算实际传输时间。 */
export function formatRemaining(bytes: number, speed: number): string {
    if (!(bytes > 0 && speed > 0) || !Number.isFinite(bytes / speed)) return ''
    const seconds = Math.ceil(bytes / speed)
    if (seconds < 60) return seconds + ' 秒'
    const minutes = Math.ceil(seconds / 60)
    if (minutes < 60) return minutes + ' 分钟'
    const rest = minutes % 60
    return (
        Math.floor(minutes / 60) + ' 小时' + (rest ? ' ' + rest + ' 分钟' : '')
    )
}

export function taskTransferText(task: TaskRecord): string {
    if (
        task.status !== 'downloading' ||
        task.audioCheckpoint ||
        !task.speed ||
        task.speed <= 0
    )
        return ''
    const eta = formatRemaining(task.fileSize - task.downloaded, task.speed)
    return formatSpeed(task.speed) + (eta ? ' · 约剩 ' + eta : '')
}
