// Run after cargo build; only synthetic local data, no music service requests.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { setTimeout as delay } from 'node:timers/promises'

const workspace = path.resolve(import.meta.dirname, '..')
const fixture = fs.mkdtempSync(
    path.join(os.tmpdir(), 'hotdownloader-monitor-http-'),
)
const downloads = path.join(fixture, 'downloads')
fs.mkdirSync(downloads)
const filePath = path.join(downloads, 'Synthetic song - Synthetic artist.wav')
const wav = Buffer.alloc(52)
wav.write('RIFF')
wav.writeUInt32LE(44, 4)
wav.write('WAVEfmt ', 8)
wav.writeUInt32LE(16, 16)
wav.writeUInt16LE(1, 20)
wav.writeUInt16LE(1, 22)
wav.writeUInt32LE(8000, 24)
wav.writeUInt32LE(16000, 28)
wav.writeUInt16LE(2, 32)
wav.writeUInt16LE(16, 34)
wav.write('data', 36)
wav.writeUInt32LE(8, 40)
fs.writeFileSync(filePath, wav)
// 队列始终先暂停再重试；这些任务仅验证控制接口，不访问音乐平台。
fs.writeFileSync(
    path.join(fixture, 'tasks.json'),
    JSON.stringify(
        Array.from({ length: 130 }, (_, index) => ({
            id: `batch-${index}`,
            platform: 'qqmusic',
            songId: index + 1,
            songMid: `syntheticBatch${index}`,
            songTitle: `Synthetic batch ${index}`,
            artist: 'Fixture',
            album: 'Fixture',
            filename: 'lowest.aac',
            quality: '48kaac',
            status: 'error',
            fileSize: 52,
            downloaded: 0,
            retryCount: 5,
            addedAt: index + 1,
            availableQualities: [
                { quality: 'flac', filename: 'synthetic.flac', size: 800 },
                { quality: '48kaac', filename: 'lowest.aac', size: 52 },
            ],
        })),
    ),
)
const db = new DatabaseSync(path.join(fixture, 'library.sqlite3'))
db.exec(
    'CREATE TABLE records(kind TEXT NOT NULL, key TEXT NOT NULL, data TEXT NOT NULL, PRIMARY KEY(kind,key)); PRAGMA user_version=1;',
)
const insert = db.prepare('INSERT INTO records VALUES(?,?,?)')
const mids = [
    'fictionalConfirm',
    'fictionalMatched',
    'fictionalFailed',
    'fictionalDone',
    'fictionalIgnored',
]
const states = [
    'pending_confirmation',
    'matched',
    'download_failed',
    'downloaded',
    'ignored',
]
const names = [
    '测试歌曲：候选待确认',
    '测试歌曲：已关联',
    '测试歌曲：失败',
    '测试歌曲：已下载',
    '测试歌曲：已忽略',
]
for (let i = 0; i < mids.length; i++) {
    insert.run(
        'entry',
        mids[i],
        JSON.stringify({
            song: {
                platform: 'qqmusic',
                id: i + 1,
                mid: mids[i],
                title: names[i],
                artist: '虚构歌手甲、虚构歌手乙',
                album: '合成测试专辑',
                qualities: [],
            },
            identity: {
                title: names[i],
                artists: ['虚构歌手甲', '虚构歌手乙'],
            },
            state: states[i],
            quality: '320kmp3',
            taskId: null,
            owned: true,
            path: i === 1 ? filePath : null,
            candidates: [],
            message:
                i === 0
                    ? '多个文件可能匹配，请选择处理方式'
                    : '仅用于本地验证的虚构数据',
            retries: i === 2 ? 3 : 0,
            nextRetry: 0,
            forceDownload: false,
        }),
    )
}
const config = {
    name: '虚构歌单 · 本地验证',
    source: 'public',
    playlistId: '123456',
    dirid: '',
    quality: '320kmp3',
    intervalMinutes: 60,
    enabled: false,
}
insert.run(
    'monitor',
    'fixture',
    JSON.stringify({
        id: 'fixture',
        ...config,
        members: mids,
        lastCheck: 0,
        nextCheck: 0,
        lastResult: '使用虚构数据验证逐曲操作',
        requested: false,
        draining: false,
    }),
)
db.close()

const probe = net.createServer()
probe.listen(0, '127.0.0.1')
await once(probe, 'listening')
const port = probe.address().port
await new Promise((resolve) => probe.close(resolve))
const binary = path.resolve(
    process.env.CARGO_TARGET_DIR ||
        path.join(workspace, 'crates/hotdownloader-server/target'),
    'debug',
    `hotdownloader-server${process.platform === 'win32' ? '.exe' : ''}`,
)
const child = spawn(binary, [], {
    cwd: workspace,
    windowsHide: true,
    stdio: ['ignore', 'ignore', 'pipe'],
    env: {
        ...process.env,
        HOTDOWNLOADER_DATA_DIR: fixture,
        HOTDOWNLOADER_DOWNLOAD_DIR: downloads,
        HOTDOWNLOADER_SCAN_DIRS: '[]',
        HOTDOWNLOADER_BIND: `127.0.0.1:${port}`,
        HOTDOWNLOADER_WEB_DIR: path.join(workspace, 'dist'),
        AUTH_USERNAME: '',
        AUTH_PASSWORD: '',
        HOTDOWNLOADER_TOKEN: 'fixture-monitor-access',
    },
})
let stderr = ''
child.stderr.on('data', (chunk) => {
    stderr += chunk
})
const childExit = once(child, 'exit')
const base = `http://127.0.0.1:${port}`
async function request(url, method = 'GET', body) {
    return fetch(base + url, {
        method,
        headers: {
            Authorization: 'Bearer fixture-monitor-access',
            'Content-Type': 'application/json',
        },
        body: body === undefined ? undefined : JSON.stringify(body),
    })
}
try {
    let started = false
    for (let i = 0; i < 100; i++) {
        if (child.exitCode !== null) throw new Error(stderr)
        try {
            if ((await fetch(base + '/healthz')).ok) {
                started = true
                break
            }
        } catch {}
        await delay(50)
    }
    assert.ok(started, `Server did not start: ${stderr}`)
    assert.equal(
        (
            await fetch(base + '/api/login/session', {
                method: 'POST',
                body: JSON.stringify({ platform: 'qqmusic', refresh: true }),
            })
        ).status,
        401,
    )
    for (const platform of ['qqmusic', 'kugou', 'netease']) {
        for (const refresh of [false, true]) {
            const response = await request('/api/login/session', 'POST', {
                platform,
                refresh,
                token: 'client-supplied-token',
            })
            assert.equal(response.status, 200)
            assert.deepEqual(await response.json(), {
                loggedIn: false,
                userId: '',
                nickname: '',
                expired: false,
                message: '',
            })
        }
    }
    const loginSetting = await request('/api/settings', 'PATCH', {
        changes: { autoRefreshLoginOnStartup: false },
        expected: { autoRefreshLoginOnStartup: null },
    })
    assert.equal(loginSetting.status, 200)
    assert.equal(
        (await loginSetting.json()).settings.autoRefreshLoginOnStartup,
        false,
    )
    assert.equal(
        (await (await request('/api/settings')).json()).settings
            .autoRefreshLoginOnStartup,
        false,
    )
    for (const action of ['playlists/created', 'playlists/created/fetch']) {
        const response = await request(`/api/music/${action}`, 'POST', {
            platform: 'kugou',
            id: 'collection_3_123_1_0',
            dirid: '0',
            userid: '123',
            token: 'client-supplied-token',
        })
        assert.equal(response.status, 400)
        const result = await response.json()
        assert.match(result.error, /请先登录酷狗/)
        assert.ok(!JSON.stringify(result).includes('client-supplied-token'))
    }
    assert.equal((await fetch(base + '/api/library')).status, 401)
    assert.equal((await fetch(base + '/api/queue')).status, 401)
    const stream = await fetch(base + '/api/events', {
        headers: { Authorization: 'Bearer fixture-monitor-access' },
        signal: AbortSignal.timeout(5000),
    })
    const reader = stream.body.pipeThrough(new TextDecoderStream()).getReader()
    let frames = ''
    async function nextQueueStatus() {
        while (true) {
            const boundary = frames.indexOf('\n\n')
            if (boundary < 0) {
                const { done, value } = await reader.read()
                assert.equal(done, false)
                frames += value
                continue
            }
            const frame = frames.slice(0, boundary)
            frames = frames.slice(boundary + 2)
            if (frame.startsWith('event: queue-updated\n')) {
                return JSON.parse(frame.split('data: ')[1])
            }
        }
    }
    try {
        assert.equal((await nextQueueStatus()).paused, false)
        assert.equal((await request('/api/queue/pause', 'POST')).status, 200)
        assert.equal((await nextQueueStatus()).paused, true)
    } finally {
        await reader.cancel()
    }
    assert.equal((await (await request('/api/queue')).json()).paused, true)
    {
        // 队列暂停时只创建合成任务，不向音源发出请求。
        const item = {
            desiredQuality: '320kmp3',
            song: {
                platform: 'qqmusic',
                id: 321,
                mid: 'batch-fixture',
                title: 'Batch fixture',
                artist: 'Test',
                album: '',
                qualities: [
                    { quality: '320kmp3', filename: 'fixture.mp3', size: 100 },
                ],
            },
        }
        for (const items of [[], Array(51).fill(item)]) {
            const invalid = await request('/api/tasks/batch', 'POST', items)
            assert.equal(invalid.status, 400)
        }
        const unsupported = {
            ...item,
            song: { ...item.song, platform: 'unknown' },
        }
        const items = Array(50).fill(item)
        items[1] = unsupported
        const batch = await request('/api/tasks/batch', 'POST', items)
        assert.equal(batch.status, 200)
        const [created, rejected, ...reused] = await batch.json()
        assert.equal(typeof rejected.Err, 'string')
        assert.equal(reused.length, 48)
        assert.ok(
            reused.every(
                (row) =>
                    row.Ok.outcome === 'existing' &&
                    row.Ok.task.id === created.Ok.task.id,
            ),
        )
        assert.equal(created.Ok.outcome, 'created')
        const priority = await request('/api/tasks/control', 'POST', {
            action: 'prioritize',
            taskIds: [created.Ok.task.id, created.Ok.task.id, 'missing'],
        })
        const priorityResult = await priority.json()
        assert.equal(priorityResult.succeeded, 1)
        assert.equal(priorityResult.failed, 1)
        assert.equal((await (await request('/api/queue')).json()).paused, true)
        assert.equal(
            (
                await request('/api/tasks/control', 'POST', {
                    action: 'prioritize',
                    statuses: ['waiting'],
                })
            ).status,
            400,
        )
        assert.equal(
            (
                await request('/api/tasks/remove', 'POST', {
                    taskIds: [created.Ok.task.id],
                    deleteFile: false,
                })
            ).status,
            200,
        )
    }
    const retry = await request('/api/tasks/batch-0/retry', 'POST', {
        quality: 'flac',
    })
    assert.equal(retry.status, 200)
    assert.equal((await retry.json()).retried, true)
    let tasks = await (await request('/api/tasks')).json()
    assert.equal(tasks.length, 130)
    assert.equal(tasks.find((task) => task.id === 'batch-0').quality, 'flac')
    assert.equal(tasks.find((task) => task.id === 'batch-0').retryCount, 0)
    assert.equal(tasks.find((task) => task.id === 'batch-0').status, 'waiting')
    const pauseWaiting = await request('/api/tasks/control', 'POST', {
        action: 'pause',
        statuses: ['waiting'],
    })
    assert.equal((await pauseWaiting.json()).succeeded, 1)
    const clearErrors = await request('/api/tasks/control', 'POST', {
        action: 'remove',
        statuses: ['error'],
    })
    assert.equal((await clearErrors.json()).succeeded, 129)
    tasks = await (await request('/api/tasks')).json()
    assert.equal(tasks.length, 1)
    assert.equal(tasks[0].status, 'paused')
    assert.equal(
        (
            await (
                await request('/api/tasks/control', 'POST', {
                    action: 'remove',
                    statuses: ['paused'],
                })
            ).json()
        ).succeeded,
        1,
    )
    assert.equal((await request('/api/queue/resume', 'POST')).status, 200)
    assert.equal((await (await request('/api/queue')).json()).paused, false)
    assert.deepEqual(await (await request('/api/tasks')).json(), [])
    assert.equal((await request('/api/library/scan', 'POST')).status, 200)
    const library = await (await request('/api/library')).json()
    assert.equal(library.fileCount, 1)
    assert.equal(library.error, null)
    assert.equal(library.directories.length, 1)
    assert.equal(library.directories[0].fileCount, 1)
    assert.equal(library.directories[0].state, 'healthy')
    assert.ok(library.directories[0].indexedAt > 0)
    assert.equal(
        (await fetch(base + '/api/monitors/fixture/history')).status,
        401,
    )
    assert.deepEqual(
        await (await request('/api/monitors/fixture/history')).json(),
        [],
    )
    assert.equal((await request('/api/monitors/missing/history')).status, 400)
    const initialList = await (await request('/api/monitors')).json()
    assert.equal(initialList.monitors[0].initialProgress.initialized, false)
    assert.equal(initialList.monitors[0].latestRound, null)
    assert.equal(
        (await request('/api/monitors', 'POST', { ...config, quality: 'ask' }))
            .status,
        400,
    )
    const created = await (
        await request('/api/monitors', 'POST', {
            ...config,
            name: '虚构歌单乙',
            playlistId: '654321',
        })
    ).json()
    assert.ok(created.id)
    const duplicate = await request('/api/monitors', 'POST', config)
    assert.equal(duplicate.status, 400)
    assert.match((await duplicate.json()).error, /已有监控/)
    assert.equal(
        (
            await request(`/api/monitors/${created.id}`, 'PATCH', {
                ...config,
                playlistId: '654321',
                name: '修改后的虚构歌单',
                intervalMinutes: 15,
            })
        ).status,
        200,
    )
    assert.equal(
        (await (await request('/api/monitors/fixture/songs')).json()).total,
        5,
    )
    const paged = await (
        await request('/api/monitors/fixture/songs?page=2&pageSize=2')
    ).json()
    assert.equal(paged.total, 5)
    assert.equal(paged.items.length, 2)
    assert.equal(paged.page, 2)
    const filtered = await (
        await request(
            '/api/monitors/fixture/songs?filter=pending_confirmation&pageSize=1',
        )
    ).json()
    assert.equal(filtered.total, 1)
    assert.equal(filtered.items[0].song.mid, 'fictionalConfirm')
    assert.equal(
        (await request('/api/monitors/fixture/songs?pageSize=1000')).status,
        400,
    )
    assert.equal((await request('/api/library/issues?page=1')).status, 200)
    assert.equal((await fetch(base + '/api/library/issues')).status, 401)
    assert.equal(
        (
            await request('/api/library/songs/fictionalConfirm', 'POST', {
                action: 'refresh',
                monitorId: 'fixture',
            })
        ).status,
        200,
    )
    const refreshed = await (
        await request('/api/monitors/fixture/songs?filter=pending_confirmation')
    ).json()
    assert.equal(refreshed.items[0].state, 'pending_confirmation')
    assert.equal(
        (
            await request('/api/library/songs/fictionalMatched', 'POST', {
                action: 'retry',
                monitorId: 'fixture',
            })
        ).status,
        400,
    )
    assert.equal(
        (
            await request('/api/library/songs/fictionalIgnored', 'POST', {
                action: 'ignore',
                monitorId: 'fixture',
            })
        ).status,
        200,
    )
    assert.equal(
        (
            await request('/api/library/songs/fictionalMatched', 'POST', {
                action: 'link',
                path: 'outside-the-library.wav',
            })
        ).status,
        400,
    )
    const indexedPath = fs.realpathSync.native(filePath)
    assert.equal(
        (
            await request('/api/library/songs/fictionalMatched', 'POST', {
                action: 'reset',
                monitorId: created.id,
            })
        ).status,
        400,
    )
    // Rust canonicalizes Windows paths with an extended-length prefix.
    const rustPath =
        process.platform === 'win32' && !indexedPath.startsWith('\\\\?\\')
            ? `\\\\?\\${indexedPath}`
            : indexedPath
    assert.equal(
        (
            await request('/api/library/songs/fictionalMatched', 'POST', {
                action: 'link',
                path: rustPath,
                monitorId: 'fixture',
            })
        ).status,
        200,
    )
    assert.deepEqual(fs.readFileSync(filePath), wav)
    assert.equal((await (await request('/api/tasks')).json()).length, 0)
    const batchUrl = '/api/monitors/fixture/decisions'
    assert.equal((await fetch(base + batchUrl, { method: 'POST' })).status, 401)
    assert.equal(
        (await fetch(base + '/api/monitors/fixture', { method: 'DELETE' }))
            .status,
        401,
    )
    assert.equal(
        (
            await request(batchUrl, 'POST', {
                mids: ['fictionalConfirm', 'fictionalDone'],
                action: 'ignore',
            })
        ).status,
        400,
    )
    let entries = (await (await request('/api/monitors/fixture/songs')).json())
        .items
    assert.equal(
        entries.find((e) => e.song.mid === 'fictionalConfirm').state,
        'pending_confirmation',
    )
    assert.equal(
        (
            await request(batchUrl, 'POST', {
                mids: ['outsider'],
                action: 'ignore',
            })
        ).status,
        400,
    )
    assert.equal(
        (
            await request(batchUrl, 'POST', {
                mids: ['fictionalConfirm'],
                action: 'reset',
            })
        ).status,
        400,
    )
    const batchResult = await request(batchUrl, 'POST', {
        mids: ['fictionalConfirm'],
        action: 'ignore',
    })
    assert.equal(batchResult.status, 200)
    assert.equal((await batchResult.json()).count, 1)
    entries = (await (await request('/api/monitors/fixture/songs')).json())
        .items
    assert.equal(
        entries.find((e) => e.song.mid === 'fictionalConfirm').state,
        'ignored',
    )
    assert.equal(
        (await request(`/api/monitors/${created.id}`, 'DELETE')).status,
        200,
    )
    assert.equal(
        (await request(`/api/monitors/${created.id}/songs`)).status,
        400,
    )
    assert.equal(
        (await request(`/api/monitors/${created.id}/check`, 'POST')).status,
        400,
    )
    assert.deepEqual(
        (await (await request('/api/monitors/fixture/songs')).json()).items,
        entries,
    )
    assert.deepEqual(fs.readFileSync(filePath), wav)
    console.log('Monitor HTTP smoke checks passed (synthetic data only).')
    if (process.argv.includes('--serve')) {
        console.log(`Fixture preview: ${base}/#/playlist/monitors`)
        console.log('Fixture token: fixture-monitor-access')
        await new Promise((resolve) => {
            process.once('SIGINT', resolve)
            process.once('SIGTERM', resolve)
        })
    }
} finally {
    child.kill()
    await childExit
    const resolved = fs.realpathSync(fixture)
    assert.equal(path.dirname(resolved), fs.realpathSync(os.tmpdir()))
    assert.ok(path.basename(resolved).startsWith('hotdownloader-monitor-http-'))
    fs.rmSync(resolved, { recursive: true })
}
