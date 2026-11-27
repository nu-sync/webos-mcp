// Runs for one SSH request. The launcher owns the private working directory
// and removes it before reporting a successful exit.
const fs = require('fs');
const net = require('net');
const readline = require('readline');
const { spawn } = require('child_process');

const [width, height, fps, seconds] = process.argv.slice(2).map(Number);
const frameBytes = width * height * 3;
const maxFrames = fps * seconds;
const reply = Buffer.from('00000018100000000a00080000000000040000000c00000096000000', 'hex');
const times = [];
let reason;
let capture;
let encoder;
let socket;
let timer;
let killTimer;
let failure;
const raw = fs.openSync('frames.rgb', 'wx');
const server = net.createServer(accept);

function stop(why) {
    if (why === 'cancelled') {
        reason = why;
        if (encoder) encoder.kill('SIGTERM');
    } else if (!reason) {
        reason = why;
    }
    if (capture && !killTimer) {
        capture.kill('SIGINT');
        killTimer = setTimeout(() => { if (capture) capture.kill('SIGKILL'); }, 2000);
    }
}

function addFrame(buffer, start) {
    if (times.length >= maxFrames) return;
    let written = 0;
    while (written < frameBytes) {
        written += fs.writeSync(raw, buffer, start + written, frameBytes - written);
    }
    times.push(process.hrtime.bigint());
    if (times.length === 1) {
        clearTimeout(timer);
        process.stdout.write('READY\n');
        timer = setTimeout(() => stop('timeout'), seconds * 1000);
    }
}

function field(buf, table, index) {
    const vtable = table - buf.readInt32LE(table);
    if (4 + index * 2 >= buf.readUInt16LE(vtable)) throw Error('missing field');
    const offset = buf.readUInt16LE(vtable + 4 + index * 2);
    if (!offset) throw Error('missing field');
    return table + offset;
}

function indirect(buf, pos) {
    return pos + buf.readUInt32LE(pos);
}

function accept(connection) {
    socket = connection;
    server.close();
    const header = Buffer.alloc(4);
    const payload = Buffer.alloc(frameBytes + 4096);
    let headerBytes = 0;
    let payloadBytes = 0;
    let size = 0;
    connection.on('error', (error) => {
        if (!reason) {
            failure = error;
            stop('failed');
        }
    });
    connection.on('data', (chunk) => {
        try {
            let offset = 0;
            while (offset < chunk.length) {
                if (headerBytes < 4) {
                    const count = Math.min(4 - headerBytes, chunk.length - offset);
                    chunk.copy(header, headerBytes, offset, offset + count);
                    headerBytes += count;
                    offset += count;
                    if (headerBytes < 4) continue;
                    size = header.readUInt32BE();
                    if (size === 0 || size > payload.length) throw Error('invalid packet length');
                }
                const count = Math.min(size - payloadBytes, chunk.length - offset);
                chunk.copy(payload, payloadBytes, offset, offset + count);
                payloadBytes += count;
                offset += count;
                if (payloadBytes !== size) continue;
                const message = payload.subarray(0, size);
                const request = indirect(message, 0);
                if (message[field(message, request, 0)] === 2) {
                    const image = indirect(message, field(message, request, 1));
                    if (message[field(message, image, 0)] !== 1) throw Error('expected RGB');
                    const rgb = indirect(message, field(message, image, 1));
                    const vector = indirect(message, field(message, rgb, 0));
                    if (message.readInt32LE(field(message, rgb, 1)) !== width ||
                        message.readInt32LE(field(message, rgb, 2)) !== height ||
                        message.readUInt32LE(vector) !== frameBytes ||
                        vector + 4 + frameBytes > size) throw Error('invalid frame');
                    if (!reason) addFrame(message, vector + 4);
                }
                connection.write(reply);
                headerBytes = 0;
                payloadBytes = 0;
            }
        } catch (error) {
            failure = error;
            stop('failed');
            connection.destroy();
        }
    });
}

function run(program, args, pidFile, setChild) {
    return new Promise((resolve, reject) => {
        const child = spawn(program, args, { stdio: 'ignore' });
        setChild(child);
        child.once('error', reject);
        if (child.pid !== undefined) {
            try {
                fs.writeFileSync(pidFile, String(child.pid), { flag: 'wx' });
            } catch (error) {
                child.kill('SIGKILL');
                reject(error);
            }
        }
        child.once('close', (code) => {
            fs.rmSync(pidFile, { force: true });
            resolve(code);
        });
    });
}

function listen() {
    return new Promise((resolve, reject) => {
        server.once('error', reject);
        server.listen(0, '127.0.0.1', resolve);
    });
}

const commands = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });

async function main() {
    // SSH can split a command across reads. Cancellation can follow Stop.
    commands.on('line', (line) => stop(line === 'stop' ? 'stopped' : 'cancelled'));
    process.stdin.once('end', () => stop('cancelled'));
    process.once('SIGTERM', () => stop('cancelled'));
    await listen();
    if (reason) {
        server.close();
        fs.closeSync(raw);
        return;
    }
    const port = server.address().port;
    timer = setTimeout(() => stop('failed'), 4000);
    const result = await run(process.env.WEBOS_MCP_RECORDER_BACKEND + '/hyperion-webos', [
        '-V', '-u', 'libhalgal', '-r', '-s', '-n', '-f', String(fps),
        '-x', String(width), '-y', String(height), '-a', '127.0.0.1', '-p', String(port)],
        'capture.pid', (child) => { capture = child; });
    capture = null;
    clearTimeout(timer);
    clearTimeout(killTimer);
    if (server.listening) server.close();
    if (socket) socket.destroy();
    fs.closeSync(raw);
    if (reason === 'cancelled') return;
    if (failure || result !== 0 || times.length < 2 || !reason) throw Error('capture failed');

    const duration = Number(times[times.length - 1] - times[0]) / 1e9;
    let largestGap = 0;
    for (let i = 1; i < times.length; ++i) {
        largestGap = Math.max(largestGap, Number(times[i] - times[i - 1]) / 1e6);
    }
    const measured = (times.length - 1) / duration;
    // Encode at the measured average rate so the clip keeps its elapsed duration.
    const rate = Math.round(measured * 1000) + '/1000';
    const encoded = await run('timeout', ['-k', '2', '18', 'gst-launch-1.0', '-q',
        'filesrc', 'location=frames.rgb', '!', 'rawvideoparse', 'format=rgb',
        'width=' + width, 'height=' + height, 'framerate=' + rate,
        '!', 'videoconvert', '!', 'video/x-raw,format=NV12',
        '!', 'v4l2h264enc', 'extra-controls=controls,video_bitrate=12000000',
        '!', 'h264parse', '!', 'mp4mux', '!', 'filesink', 'location=clip.mp4'],
        'encoder.pid', (child) => { encoder = child; });
    encoder = null;
    if (reason === 'cancelled') return;
    if (encoded !== 0) throw Error('encode failed');
    const bytes = fs.statSync('clip.mp4').size;
    if (bytes < 32 || bytes > 16 * 1024 * 1024) throw Error('invalid clip size');
    const clip = fs.readFileSync('clip.mp4');
    process.stdout.write(JSON.stringify({
        width, height, frames: times.length, duration_ms: Math.round(duration * 1000),
        measured_fps: measured, largest_gap_ms: largestGap, finished_by: reason, bytes
    }) + '\n');
    await new Promise((resolve, reject) => process.stdout.write(clip, (error) => {
        if (error) reject(error); else resolve();
    }));
}

main().catch(() => { process.exitCode = 1; }).finally(() => {
    clearTimeout(timer);
    clearTimeout(killTimer);
    commands.close();
    process.stdin.pause();
    if (server.listening) server.close();
    if (socket) socket.destroy();
});
