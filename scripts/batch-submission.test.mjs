import assert from 'node:assert/strict'
import test from 'node:test'
import {
    createBatchSubmission,
    createDownloadSubmission,
} from '../src/utils/batchSubmission.ts'

test('stopping an in-flight batch waits for that request and submits no later songs', async () => {
    let progress
    const batch = createBatchSubmission((value) => {
        progress = value
    }, 0)
    const submitted = []
    let release
    const run = batch.run([1, 2, 3, 4], async (song) => {
        submitted.push(song)
        await new Promise((resolve) => {
            release = resolve
        })
    })
    const stopped = batch.stop()
    assert.equal(progress.stopping, true)
    assert.deepEqual(submitted, [1])
    release()
    await Promise.all([run, stopped])
    assert.deepEqual(submitted, [1])
    assert.deepEqual(progress, {
        running: false,
        stopping: false,
        processed: 1,
        total: 4,
    })
})

test('stopping interrupts the submission buffer and permits a new batch', async () => {
    let progress
    const batch = createBatchSubmission((value) => {
        progress = value
    }, 10000)
    const submitted = []
    const run = batch.run([1, 2], async (song) => {
        submitted.push(song)
    })
    await new Promise((resolve) => setTimeout(resolve, 5))
    await batch.stop()
    await run
    assert.deepEqual(submitted, [1])
    await batch.run([3], async (song) => {
        submitted.push(song)
    })
    assert.deepEqual(submitted, [1, 3])
    assert.equal(progress.running, false)
})

test('overlapping submissions are rejected and failed requests release the batch', async () => {
    const batch = createBatchSubmission(() => {}, 0)
    let reject
    const first = batch.run(
        [1, 2],
        () =>
            new Promise((_, fail) => {
                reject = fail
            }),
    )
    await assert.rejects(
        batch.run([3], async () => {}),
        /已有一批/,
    )
    reject(new Error('storage unavailable'))
    await assert.rejects(first, /storage unavailable/)
    await batch.run([4], async () => {})
})

test('chunked submission counts songs and stops before the next chunk', async () => {
    let progress
    const batch = createBatchSubmission((state) => {
        progress = state
    })
    const submitted = []
    await batch.run(
        [[1, 2], [3]],
        async (chunk) => {
            submitted.push(...chunk)
            void batch.stop()
        },
        (chunk) => chunk.length,
    )
    assert.deepEqual(submitted, [1, 2])
    assert.equal(progress.processed, 2)
    assert.equal(progress.total, 3)
})

test('remembered duplicate decisions resubmit only conflicts and expire with the batch', async () => {
    const calls = []
    const send = async (requests) => {
        calls.push(requests.map((r) => [r.song.title, r.duplicateAction]))
        return requests.map(({ song, duplicateAction }) => ({
            Ok:
                song.title === 'new' || duplicateAction
                    ? { outcome: 'created', task: { status: 'waiting' } }
                    : { outcome: 'needs_confirmation', song_title: song.title },
        }))
    }
    const choices = []
    const ask = async (title) => {
        choices.push(title)
        return { action: 'rename', applyToRest: true }
    }
    const signal = new AbortController().signal
    const first = createDownloadSubmission('flac', send, ask)
    await first.submit(
        [{ title: 'a' }, { title: 'new' }, { title: 'b' }],
        signal,
    )
    await first.submit([{ title: 'c' }], signal)
    assert.deepEqual(calls[1], [
        ['a', 'rename'],
        ['b', 'rename'],
    ])
    assert.deepEqual(calls[2], [['c', 'rename']])
    assert.deepEqual(choices, ['a'])
    assert.equal(first.summary.created, 4)
    await createDownloadSubmission('flac', send, ask).submit(
        [{ title: 'd' }],
        signal,
    )
    assert.deepEqual(choices, ['a', 'd'])
})

test('skip one, overwrite remaining and stop while confirming', async () => {
    const seen = []
    const send = async (requests) =>
        requests.map(({ song, duplicateAction }) => {
            if (duplicateAction) seen.push([song.title, duplicateAction])
            return {
                Ok: duplicateAction
                    ? { outcome: 'created', task: { status: 'waiting' } }
                    : { outcome: 'needs_confirmation', song_title: song.title },
            }
        })
    const controller = new AbortController()
    const songs = ['a', 'b', 'c'].map((title) => ({ title }))
    const run = createDownloadSubmission('flac', send, async (title) =>
        title === 'a'
            ? { action: 'cancel', applyToRest: false }
            : { action: 'overwrite', applyToRest: true },
    )
    await run.submit(songs, controller.signal)
    assert.equal(run.summary.skipped, 1)
    assert.deepEqual(seen, [
        ['b', 'overwrite'],
        ['c', 'overwrite'],
    ])
    const stopped = createDownloadSubmission('flac', send, async () => {
        controller.abort()
        return { action: 'overwrite', applyToRest: true }
    })
    await stopped.submit(songs, controller.signal)
    assert.equal(seen.length, 2)
})
