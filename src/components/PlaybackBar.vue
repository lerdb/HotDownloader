<template>
    <section v-if="player.song" class="playback-bar" aria-label="在线播放器">
        <div class="player-heading">
            <div class="track-info">
                <div class="track-title" :title="player.song.title">
                    {{ player.song.title }}
                </div>
                <div class="track-subtitle">
                    <span v-if="player.error" class="player-error" role="alert">
                        <n-popover
                            trigger="click"
                            placement="top-start"
                            style="
                                max-width: min(360px, calc(100vw - 32px));
                                max-height: 50vh;
                                overflow: auto;
                                overflow-wrap: anywhere;
                                white-space: pre-wrap;
                            "
                        >
                            <template #trigger>
                                <button
                                    type="button"
                                    class="player-error-button"
                                >
                                    {{ player.error }}
                                </button>
                            </template>
                            {{ player.error }}
                        </n-popover>
                    </span>
                    <template v-else>
                        <span class="track-artist">
                            {{ player.song.artist
                            }}<template v-if="player.source">
                                · {{ player.source.quality }}
                            </template>
                        </span>
                        <span class="player-status" role="status">
                            <template
                                v-if="
                                    player.status === 'loading' ||
                                    player.buffering
                                "
                            >
                                {{
                                    player.source
                                        ? '正在缓冲…'
                                        : '正在获取试听链接…'
                                }}
                            </template>
                        </span>
                    </template>
                </div>
            </div>
            <n-button
                v-if="player.queue.length > 1"
                size="small"
                circle
                quaternary
                aria-label="上一首"
                title="上一首"
                :disabled="player.queueIndex <= 0"
                @click="player.changeTrack(-1)"
            >
                <svg
                    width="18"
                    height="18"
                    viewBox="0 0 24 24"
                    fill="currentColor"
                    aria-hidden="true"
                >
                    <path d="M5 5h2v14H5zm14 0L8 12l11 7z" />
                </svg>
            </n-button>
            <n-button
                size="small"
                circle
                quaternary
                :aria-label="toggleLabel"
                :title="toggleLabel"
                :loading="player.status === 'loading'"
                @click="player.toggle()"
            >
                <template #icon>
                    <svg
                        width="18"
                        height="18"
                        viewBox="0 0 24 24"
                        fill="currentColor"
                        aria-hidden="true"
                    >
                        <path
                            v-if="player.status === 'playing'"
                            d="M6 5h4v14H6zm8 0h4v14h-4z"
                        />
                        <path
                            v-else-if="player.status === 'error'"
                            d="M17.65 6.35A7.95 7.95 0 0 0 12 4a8 8 0 1 0 7.93 9h-2.02A6 6 0 1 1 12 6c1.66 0 3.14.69 4.22 1.78L13 11h7V4z"
                        />
                        <path v-else d="M8 5v14l11-7z" />
                    </svg>
                </template>
            </n-button>
            <n-button
                v-if="player.queue.length > 1"
                size="small"
                circle
                quaternary
                aria-label="下一首"
                title="下一首"
                :disabled="player.queueIndex >= player.queue.length - 1"
                @click="player.changeTrack(1)"
            >
                <svg
                    width="18"
                    height="18"
                    viewBox="0 0 24 24"
                    fill="currentColor"
                    aria-hidden="true"
                >
                    <path d="M17 5h2v14h-2zM5 5l11 7-11 7z" />
                </svg>
            </n-button>
            <n-button
                size="small"
                circle
                quaternary
                aria-label="播放列表"
                aria-haspopup="dialog"
                title="播放列表"
                @click="showQueue = true"
            >
                <svg
                    width="18"
                    height="18"
                    viewBox="0 0 24 24"
                    fill="none"
                    aria-hidden="true"
                >
                    <path
                        d="M4 6h16M4 12h16M4 18h10"
                        stroke="currentColor"
                        stroke-width="2"
                        stroke-linecap="round"
                    />
                </svg>
            </n-button>
            <n-button
                size="small"
                circle
                quaternary
                aria-label="关闭播放器"
                title="关闭播放器"
                @click="player.stop()"
            >
                <svg
                    width="18"
                    height="18"
                    viewBox="0 0 24 24"
                    fill="none"
                    aria-hidden="true"
                >
                    <path
                        d="M6 6l12 12M18 6 6 18"
                        stroke="currentColor"
                        stroke-width="2"
                        stroke-linecap="round"
                    />
                </svg>
            </n-button>
        </div>
        <div class="player-controls">
            <span class="time-label">{{ formatTime(player.currentTime) }}</span>
            <input
                class="seek-slider"
                type="range"
                min="0"
                :max="player.duration || 1"
                step="0.1"
                :value="player.currentTime"
                :disabled="player.duration <= 0"
                aria-label="播放进度"
                :aria-valuetext="`${formatTime(player.currentTime)} / ${formatTime(player.duration)}`"
                @input="player.seek(inputValue($event))"
            />
            <span class="time-label">{{ formatTime(player.duration) }}</span>
            <label class="volume-control">
                <span>音量</span>
                <input
                    type="range"
                    min="0"
                    max="1"
                    step="0.01"
                    :value="player.volume"
                    aria-label="音量"
                    @input="player.setVolume(inputValue($event))"
                />
            </label>
        </div>
        <n-modal
            v-model:show="showQueue"
            preset="card"
            class="playback-queue"
            style="width: min(420px, calc(100vw - 32px))"
            :title="`播放列表（${player.queueIndex + 1}/${player.queue.length}）`"
            aria-label="播放列表"
            @after-enter="scrollToCurrentTrack"
        >
            <ol ref="queueList" class="queue-list" tabindex="0">
                <li v-for="(song, index) in player.queue" :key="index">
                    <button
                        type="button"
                        class="queue-track-button"
                        :aria-current="
                            index === player.queueIndex ? 'true' : undefined
                        "
                        @click="player.playTrackAt(index)"
                    >
                        <span>{{ song.title }}</span>
                        <span v-if="song.artist" class="queue-track-artist">
                            {{ song.artist }}
                        </span>
                    </button>
                </li>
            </ol>
        </n-modal>
    </section>
</template>

<script setup lang="ts">
import { NButton, NModal, NPopover } from 'naive-ui'
import { computed, ref, useTemplateRef, watch } from 'vue'
import { usePlayerStore } from '../stores/playerStore'

const player = usePlayerStore()
const showQueue = ref(false)
const queueList = useTemplateRef<HTMLOListElement>('queueList')
const toggleLabel = computed(() => {
    if (player.status === 'playing') return '暂停'
    if (player.status === 'error') return '重试'
    return '播放'
})

watch(
    () => player.queue.length,
    (length) => {
        if (length === 0) showQueue.value = false
    },
)

function scrollToCurrentTrack() {
    queueList.value
        ?.querySelector('[aria-current="true"]')
        ?.scrollIntoView({ block: 'nearest' })
}

function inputValue(event: Event): number {
    return Number((event.target as HTMLInputElement).value)
}
function formatTime(value: number): string {
    const seconds = Number.isFinite(value) ? Math.max(0, Math.floor(value)) : 0
    return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`
}
</script>

<style scoped>
.playback-bar {
    flex-shrink: 0;
    padding: 10px calc(16px + var(--safe-area-right)) 10px
        calc(16px + var(--safe-area-left));
    border-top: 1px solid var(--border-color);
    background: var(--bg-sidebar);
}
.player-heading,
.player-controls,
.volume-control {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
}
.track-info {
    flex: 1;
    min-width: 0;
}
.track-title,
.track-artist,
.player-status,
.player-error-button {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
}
.track-title {
    font-weight: 500;
}
.track-subtitle {
    display: flex;
    align-items: center;
    height: 1.5em;
    line-height: 1.5;
}
.player-status {
    flex-shrink: 0;
    max-width: 100%;
}
.player-status:not(:empty) {
    margin-inline-start: 6px;
    max-width: calc(100% - 6px);
}
.track-subtitle,
.time-label,
.volume-control,
.queue-track-artist {
    font-size: 12px;
    color: var(--color-text-secondary);
}
.player-controls {
    margin-top: 8px;
}
.seek-slider {
    flex: 1;
    min-width: 0;
}
.time-label {
    flex-shrink: 0;
    font-variant-numeric: tabular-nums;
}
input[type='range'] {
    accent-color: #18a058;
    cursor: pointer;
    margin: 0;
    height: 24px;
}
.volume-control input {
    width: 72px;
    min-width: 0;
}
.player-error {
    min-width: 0;
    color: #d03050;
}
.player-error-button {
    display: block;
    max-width: 100%;
    border: 0;
    background: transparent;
    color: inherit;
    font: inherit;
    text-align: start;
    text-decoration: underline;
    cursor: pointer;
}
.player-error-button:focus-visible {
    outline: 1px solid currentColor;
    outline-offset: -1px;
}
:global(.playback-queue) {
    max-height: calc(
        100vh - 32px - var(--safe-area-top) - var(--safe-area-bottom)
    );
    max-height: calc(
        100dvh - 32px - var(--safe-area-top) - var(--safe-area-bottom)
    );
}
:global(.playback-queue > .n-card-content) {
    display: flex;
    flex-direction: column;
    min-height: 0;
}
.queue-list {
    min-height: 0;
    max-height: 55vh;
    margin: 0;
    padding: 0 8px 0 3em;
    overflow-y: auto;
}
.queue-track-button {
    display: block;
    width: 100%;
    padding: 6px 8px;
    border: 0;
    border-radius: 6px;
    background: transparent;
    color: inherit;
    font: inherit;
    text-align: start;
    overflow-wrap: anywhere;
    cursor: pointer;
}
.queue-track-button:hover,
.queue-track-button[aria-current='true'] {
    background: var(--bg-content);
}
.queue-track-button:focus-visible {
    outline: 2px solid var(--color-primary);
    outline-offset: -2px;
}
.queue-track-button[aria-current='true'] {
    color: var(--color-primary);
    font-weight: 600;
}
.queue-track-artist {
    display: block;
    font-weight: 400;
}
@media (max-width: 767px) {
    :global(.playback-queue > .n-card-header),
    :global(.playback-queue > .n-card-content) {
        padding-inline: 12px;
    }
    .player-heading {
        gap: 6px;
    }
    .player-heading :deep(.n-button) {
        min-height: 36px;
    }
    .player-controls {
        gap: 6px;
    }
    .volume-control {
        gap: 4px;
    }
    .volume-control input {
        width: 48px;
    }
}
</style>
