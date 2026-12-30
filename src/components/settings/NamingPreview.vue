<template>
    <n-form-item label="示例">
        <div class="preview-container">
            <div class="preview-line">
                <span class="preview-label">歌手：</span>
                <code class="preview-value">{{ exampleArtists }}</code>
            </div>
            <div class="preview-line">
                <span class="preview-label">保存路径：</span>
                <code class="preview-value">{{ examplePath }}</code>
            </div>
        </div>
    </n-form-item>
</template>

<script setup lang="ts">
import { computed } from 'vue'
import { NFormItem } from 'naive-ui'
import { useSettingsStore } from '../../stores/settingsStore'

const settingsStore = useSettingsStore()

// 用于预览的示例歌曲信息。artist 字段在示例中按用户配置的歌手分隔符拼接，
// 这样两个设置的修改可以即时在同一个示例里看到效果。
const exampleSong = {
    song: '千里之外',
    artistList: ['周杰伦', '费玉清'],
    album: '依然范特西',
    quality: 'flac',
}

// 同下载核心一样，先分隔模板，再清理各级目录中的元数据。
function sanitize(raw: string) {
    const name = raw.replace(/[\\/:*?"<>|\x00-\x1f]/g, '_')
    const base = name.split('.')[0]?.trimEnd() ?? ''
    return /^(CON|PRN|AUX|NUL|(?:COM|LPT)[1-9¹²³])$/i.test(base)
        ? '_' + name
        : name
}

// 当前配置下的多歌手拼接结果（空值时回退为中文顿号）
const exampleArtists = computed(() => {
    const sep = settingsStore.settings.artistSeparator || '、'
    return exampleSong.artistList.join(sep)
})

function expand(template: string) {
    return template
        .replaceAll('{song}', exampleSong.song)
        .replaceAll('{artist}', () => exampleArtists.value)
        .replaceAll('{album}', exampleSong.album)
        .replaceAll('{quality}', exampleSong.quality)
}

const examplePath = computed(() => {
    const { downloadDir, directoryTemplate, namingTemplate, safFolderName } =
        settingsStore.settings
    const saf = downloadDir === 'saf://'
    const root = saf
        ? safFolderName || 'SAF 文件夹'
        : downloadDir || '默认下载目录'
    const folders = saf
        ? []
        : directoryTemplate
              .split(/[\\/]/)
              .map((part) => part.trim())
              .filter(Boolean)
              .map(
                  (part) =>
                      sanitize(
                          expand(part)
                              .trim()
                              .replace(/[ .]+$/, ''),
                      ) || '未知',
              )
    const name = sanitize(expand(namingTemplate))
    const stem = name.trim() ? name : sanitize(expand('{song} - {artist}'))
    const separator = root.includes('\\') ? '\\' : '/'
    return [root.replace(/[\\/]+$/, ''), ...folders, stem + '.flac'].join(
        separator,
    )
})
</script>

<style scoped>
.preview-container {
    min-width: 0;
    width: 100%;
    display: flex;
    flex-direction: column;
    gap: 4px;
}

.preview-line {
    display: block;
    /* 确保每行占满 */
    width: 100%;
    font-size: 12px;
    color: var(--color-text-secondary);
    line-height: 1.8;
    word-break: break-all;
}

.preview-label {
    color: var(--color-text-secondary);
    margin-right: 4px;
}

.preview-value {
    color: var(--color-text);
    font-family: monospace;
    font-size: 12px;
    background: rgba(127, 127, 127, 0.15);
    padding: 1px 4px;
    border-radius: 3px;
}
</style>
