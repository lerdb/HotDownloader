import assert from 'node:assert/strict'
import test from 'node:test'
import { readFileSync } from 'node:fs'
import vm from 'node:vm'
import ts from 'typescript'
import * as vue from 'vue'
import * as pinia from 'pinia'
import { createBatchSubmission } from '../src/utils/batchSubmission.ts'
import { formatRemaining, taskTransferText } from '../src/utils/format.ts'
import { filterTasks, taskFocusId } from '../src/utils/taskFocus.ts'

test('monitor task link finds a task beyond page one regardless of old status tab', () => {
    const tasks = Array.from({ length: 125 }, (_, i) => ({
        id: `task-${i}`,
        status: i === 124 ? 'completed' : 'waiting',
    }))
    const focused = filterTasks(
        tasks,
        'error',
        taskFocusId('/task', 'task-124'),
    )
    assert.deepEqual(focused, [tasks[124]])
    assert.equal(focused.slice(0, 50).length, 1)
})

test('focus follows status changes and reports a removed task as missing', () => {
    const target = { id: 'chosen', status: 'waiting' }
    assert.equal(filterTasks([target], 'error', 'chosen')[0], target)
    target.status = 'completed'
    assert.equal(
        filterTasks([target], 'error', 'chosen')[0].status,
        'completed',
    )
    assert.deepEqual(filterTasks([], 'all', 'chosen'), [])
    assert.deepEqual(
        filterTasks([{ id: 'another', status: 'waiting' }], 'all', 'chosen'),
        [],
    )
})

test('leaving task view or clearing focus restores normal tab filtering', () => {
    const tasks = [
        { id: 'a', status: 'waiting' },
        { id: 'b', status: 'error' },
    ]
    assert.equal(taskFocusId('/playlist/monitors', 'a'), '')
    assert.equal(taskFocusId('/task', ['a', 'b']), '')
    assert.equal(taskFocusId('/task', undefined), '')
    assert.deepEqual(filterTasks(tasks, 'error', ''), [tasks[1]])
    assert.deepEqual(filterTasks(tasks, 'all', ''), tasks)
})

async function taskSession(list, actions = {}) {
    let handlers,
        queueReads = 0
    const timers = new Map()
    const modules = {
        vue,
        pinia,
        '../api/runtimeApi': { isNativeRuntime: () => false },
        '../api/taskTransport': {
            taskTransport: {
                list,
                ...actions,
                createBatch: async () => [],
                queueStatus: async () => {
                    queueReads++
                    return { paused: false }
                },
                subscribe: async (events) => {
                    handlers = events
                    return () => {}
                },
            },
        },
        '../utils/batchSubmission': { createBatchSubmission },
    }
    const exports = {}
    const source = readFileSync(
        new URL('../src/stores/taskStore.ts', import.meta.url),
        'utf8',
    )
    const timer = (fn, ms) => {
        timers.set(ms, fn)
        return ms
    }
    vm.runInNewContext(
        ts.transpileModule(source, {
            compilerOptions: {
                module: ts.ModuleKind.CommonJS,
                target: ts.ScriptTarget.ES2022,
            },
        }).outputText,
        {
            exports,
            require: (name) => modules[name] ?? {},
            window: {},
            console,
            setTimeout: timer,
            setInterval: timer,
            clearTimeout: (id) => timers.delete(id),
            clearInterval: (id) => timers.delete(id),
        },
    )
    const store = exports.useTaskStore(pinia.createPinia())
    const cleanup = await store.setupListeners()
    return {
        store,
        get handlers() {
            return handlers
        },
        timers,
        cleanup,
        queueReads: () => queueReads,
    }
}

test('late events from a closed subscription cannot overwrite a new session', async () => {
    const session = await taskSession(async () => [])
    const { store, handlers: old, cleanup } = session
    cleanup()
    const unsubscribe = await store.setupListeners()
    session.handlers.connection('connected')
    session.handlers.snapshot([{ id: 'keep', status: 'waiting' }])
    old.connection('disconnected')
    old.activity(123)
    old.snapshot([])
    old.updated({ id: 'late', status: 'completed' })
    old.removed('keep')
    old.queue({ paused: true })
    assert.equal(store.connectionStatus, 'connected')
    assert.equal(store.lastServerActivityAt, null)
    assert.equal(store.queueStatus.paused, false)
    assert.equal(store.tasks.length, 1)
    assert.equal(store.tasks[0].id, 'keep')
    unsubscribe()
})

test('SSE initializes tasks once, coalesces progress and discards stale updates', async () => {
    const { store, handlers, timers, cleanup, queueReads } = await taskSession(
        async () => {
            assert.fail('SSE already supplied the snapshot')
        },
    )
    const row = { id: 'one', status: 'downloading', downloaded: 1 }
    handlers.snapshot([row])
    assert.equal(timers.has(5000), false)
    handlers.queue({ paused: false })
    await timers.get(30000)()
    assert.equal(queueReads(), 0)
    handlers.connection('reconnecting')
    await timers.get(30000)()
    assert.equal(queueReads(), 1)
    const list = store.tasks
    handlers.updated({ ...row, downloaded: 2 })
    handlers.updated({ ...row, downloaded: 3 })
    assert.equal(store.getTask('one').downloaded, 1)
    timers.get(150)()
    assert.equal(store.getTask('one').downloaded, 3)
    assert.equal(store.tasks, list)
    handlers.updated({ ...row, downloaded: 4 })
    handlers.updated({ ...row, status: 'completed', downloaded: 5 })
    timers.get(150)()
    assert.equal(store.getTask('one').downloaded, 5)
    assert.equal(store.counts.downloading, 0)
    assert.equal(store.counts.completed, 1)
    handlers.removed('one')
    assert.equal(store.counts.total, 0)
    assert.equal(store.counts.completed, 0)
    cleanup()
})

test('late HTTP fallback cannot overwrite a newer SSE snapshot or hold up events', async () => {
    let resolve
    const pending = new Promise((done) => {
        resolve = done
    })
    const { store, handlers, timers, cleanup } = await taskSession(
        () => pending,
    )
    timers.get(5000)()
    handlers.snapshot([{ id: 'live', status: 'waiting' }])
    handlers.updated({ id: 'live', status: 'paused' })
    assert.equal(store.counts.paused, 1)
    resolve([{ id: 'stale', status: 'waiting' }])
    await new Promise((done) => setImmediate(done))
    assert.equal(store.tasks.length, 1)
    assert.equal(store.getTask('live').status, 'paused')
    cleanup()
})

test('mixed retries preserve completed audio and interrupted tasks resume in chunks', async () => {
    const retries = []
    const sizes = []
    const { store, handlers, cleanup } = await taskSession(async () => [], {
        retry: async (id, quality) => {
            retries.push([id, quality])
            return true
        },
        controlTasks: async ({ action, taskIds }) => {
            assert.equal(action, 'resume')
            sizes.push(taskIds.length)
            return { succeeded: taskIds.length, failed: 0, errors: [] }
        },
    })
    handlers.snapshot([
        { id: 'audio', status: 'error', audioCheckpoint: { size: 123 } },
        { id: 'network', status: 'error' },
    ])
    await store.retryTasks(['audio', 'network'], 'flac')
    assert.deepEqual(retries, [
        ['audio', undefined],
        ['network', 'flac'],
    ])
    const result = await store.resumeTasks(
        Array.from({ length: 125 }, (_, i) => String(i)),
    )
    assert.deepEqual(sizes, [50, 50, 25])
    assert.equal(result.succeeded, 125)
    cleanup()
})

test('task search combines words, source, actual quality, status and error across pages', () => {
    const tasks = Array.from({ length: 120 }, (_, index) => ({
        id: String(index),
        songTitle: 'Night',
        artist: '歌手乙',
        album: 'Live',
        filename: 'night.mp3',
        platform: index < 110 ? 'kuwo' : 'qqmusic',
        quality: index % 2 ? 'flac' : '320kmp3',
        status: 'error',
        errorKind: index < 115 ? 'storage' : 'network',
    }))
    const filters = {
        keyword: '  NIGHT  歌手乙 live ',
        platform: 'qqmusic',
        quality: 'flac',
        errorKind: 'network',
    }
    assert.deepEqual(
        filterTasks(tasks, 'error', '', filters).map((t) => t.id),
        ['115', '117', '119'],
    )
    assert.equal(filterTasks(tasks, 'completed', '', filters).length, 0)
    assert.deepEqual(filterTasks(tasks, 'completed', '0', filters), [tasks[0]])
    assert.equal(
        filterTasks(tasks, 'all', '', { ...filters, keyword: 'unknown' })
            .length,
        0,
    )
    assert.equal(
        filterTasks(tasks, 'all', '', { ...filters, keyword: '.mp3' }).length,
        3,
    )
})

test('queue totals track progress, status changes, unknown sizes and snapshot replacement', async () => {
    const { store, handlers, timers, cleanup } = await taskSession(
        async () => [],
    )
    const row = {
        id: 'a',
        status: 'downloading',
        downloaded: 100,
        fileSize: 500,
        speed: 10,
    }
    handlers.snapshot([
        row,
        { ...row, id: 'second', speed: 15 },
        { ...row, id: 'queued', status: 'waiting' },
        { ...row, id: 'missing', fileSize: 0, speed: 0 },
        { ...row, id: 'paused', status: 'paused' },
        { ...row, id: 'done', status: 'completed', downloaded: 501 },
        {
            ...row,
            id: 'tags',
            status: 'waiting',
            audioCheckpoint: { size: 500 },
        },
    ])
    assert.deepEqual(
        { ...store.stats },
        {
            completedBytes: 501,
            remainingBytes: 1200,
            speed: 25,
            unknownSizes: 1,
        },
    )
    handlers.removed('missing')
    handlers.updated({ ...row, id: 'second', status: 'paused' })
    handlers.updated({ ...row, downloaded: 200, speed: 20 })
    handlers.updated({ ...row, downloaded: 300, speed: 30 })
    timers.get(150)()
    assert.deepEqual(
        { ...store.stats },
        {
            completedBytes: 501,
            remainingBytes: 600,
            speed: 30,
            unknownSizes: 0,
        },
    )
    handlers.updated({ ...row, status: 'completed', downloaded: 500 })
    handlers.removed('done')
    assert.deepEqual(
        { ...store.stats },
        { completedBytes: 500, remainingBytes: 400, speed: 0, unknownSizes: 0 },
    )
    handlers.snapshot([])
    assert.deepEqual(
        { ...store.stats },
        { completedBytes: 0, remainingBytes: 0, speed: 0, unknownSizes: 0 },
    )
    cleanup()
})

test('ETA only appears during measured transfers with bytes remaining', () => {
    const task = {
        status: 'downloading',
        fileSize: 4096,
        downloaded: 1024,
        speed: 1024,
    }
    assert.equal(taskTransferText(task), '1.0 KB/s · 约剩 3 秒')
    assert.equal(taskTransferText({ ...task, status: 'paused' }), '')
    assert.equal(taskTransferText({ ...task, fileSize: 0 }), '1.0 KB/s')
    assert.equal(taskTransferText({ ...task, speed: 0 }), '')
    assert.equal(formatRemaining(-10, 1), '')
    assert.equal(formatRemaining(0, 1), '')
    assert.equal(formatRemaining(1, 10), '1 秒')
    assert.equal(formatRemaining(70, 1), '2 分钟')
    assert.equal(formatRemaining(3660, 1), '1 小时 1 分钟')
})
