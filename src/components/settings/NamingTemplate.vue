<template>
    <n-form-item
        label="下载子目录模板"
        :validation-status="invalid ? 'error' : undefined"
    >
        <n-input
            :value="draft"
            :disabled="saf"
            placeholder="留空直接保存，或输入 {artist}/{album}"
            clearable
            @update:value="updateDirectory"
        />
        <template #feedback>
            <div v-if="saf" class="template-help">
                SAF 模式直接保存到授权文件夹，子目录模板暂不生效。
            </div>
            <span v-else-if="invalid"
                >请输入最多四级的相对目录，不能包含盘符、冒号、. 或 ..
                目录，最长 512 字节。</span
            >
            <div v-else class="template-help">
                用 /
                分隔，最多四级。可使用下方文件命名变量，留空直接保存到下载目录。
            </div>
        </template>
    </n-form-item>
    <n-form-item label="文件命名模板">
        <n-input
            :value="settingsStore.settings.namingTemplate"
            @update:value="
                (val) => (settingsStore.settings.namingTemplate = val)
            "
            placeholder="{song} - {artist}"
        />
        <template #feedback>
            <div class="template-help">
                可使用变量：<code>{song}</code>（歌名）、<code>{artist}</code>（歌手）、<code>{album}</code>（专辑）、<code>{quality}</code>（音质）<br />
                若替换后结果为空或仅含非法字符，将自动使用默认模板“歌名 - 歌手”
            </div>
        </template>
    </n-form-item>
</template>

<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { NFormItem, NInput } from 'naive-ui'
import { useSettingsStore } from '../../stores/settingsStore'

const settingsStore = useSettingsStore()
const saf = computed(() => settingsStore.settings.downloadDir === 'saf://')
const draft = ref(settingsStore.settings.directoryTemplate)
watch(
    () => settingsStore.settings.directoryTemplate,
    (value) => {
        draft.value = value
    },
)
const invalid = computed(() => {
    const template = draft.value.trim()
    const parts = template
        .split(/[\\/]/)
        .map((part) => part.trim())
        .filter(Boolean)
    return (
        !saf.value &&
        (/^[\\/]|:/.test(template) ||
            parts.length > 4 ||
            parts.some((part) => /^[. ]+$/.test(part)) ||
            new TextEncoder().encode(template).length > 512)
    )
})
function updateDirectory(value: string) {
    draft.value = value
    if (!invalid.value) settingsStore.settings.directoryTemplate = value
}
</script>

<style scoped>
.template-help {
    font-size: 12px;
    color: var(--color-text-secondary);
    margin-top: 4px;
    line-height: 1.6;
}

code {
    background: rgba(127, 127, 127, 0.15);
    padding: 1px 4px;
    border-radius: 3px;
    font-family: monospace;
    font-size: 12px;
    color: inherit;
}
</style>
