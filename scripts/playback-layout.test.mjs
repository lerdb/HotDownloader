import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { existsSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import test from 'node:test'
import vue from '@vitejs/plugin-vue'
import { createServer } from 'vite'

const browser =
    process.env.PLAYBACK_TEST_BROWSER ??
    [
        'C:/Program Files/Google/Chrome/Application/chrome.exe',
        'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
        '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
        '/usr/bin/google-chrome',
        '/usr/bin/chromium',
    ].find(existsSync)

test('playback messages keep the player layout stable', async (t) => {
    assert.ok(
        browser,
        '将 PLAYBACK_TEST_BROWSER 设为 Chrome 或 Edge 可执行文件路径',
    )
    const results = new Map()
    const server = await createServer({
        root: fileURLToPath(new URL('..', import.meta.url)),
        configFile: false,
        cacheDir: 'node_modules/.vite-playback-layout',
        plugins: [
            vue(),
            {
                name: 'playback-layout-results',
                configureServer(server) {
                    server.middlewares.use(
                        '/__playback-layout-result',
                        (req, res) => {
                            const { searchParams } = new URL(
                                req.url,
                                'http://127.0.0.1',
                            )
                            res.writeHead(204).end()
                            results
                                .get(Number(searchParams.get('width')))
                                ?.resolve(searchParams)
                        },
                    )
                },
            },
        ],
        optimizeDeps: { entries: ['scripts/playback-layout.html'] },
        server: { port: 0, host: '127.0.0.1', hmr: false },
    })
    t.after(() => server.close())
    await server.listen()
    const base = server.resolvedUrls.local[0]

    for (const width of [960, 320]) {
        await t.test(`${width}px viewport`, async (viewport) => {
            const result = Promise.withResolvers()
            results.set(width, result)
            const url = new URL(
                `scripts/playback-layout.html?width=${width}`,
                base,
            )
            const child = spawn(
                browser,
                [
                    '--headless',
                    '--disable-background-networking',
                    '--no-first-run',
                    '--no-default-browser-check',
                    '--window-size=1100,700',
                    url.href,
                ],
                { windowsHide: true, stdio: 'ignore' },
            )
            child.once('error', result.reject)
            child.once('exit', (code) => {
                result.reject(
                    new Error(`浏览器未返回测试结果即退出（${code}）`),
                )
            })
            const timeout = setTimeout(() => {
                result.reject(new Error('等待浏览器布局测试结果超时'))
            }, 45_000)
            try {
                const report = await result.promise
                const message = report.get('message')
                assert.equal(report.get('ok'), 'true', message)
                viewport.diagnostic(message)
            } finally {
                clearTimeout(timeout)
                child.kill()
                results.delete(width)
            }
        })
    }
})
