// Kimi's model fetch uses the Node global. Relay only the native request over anonymous
// stdio. The host validates the destination, model, operation and limits independently.
const readline = require('node:readline');

let used = false;
globalThis.fetch = async (input, init) => {
    const request = new Request(input, init);
    if (used || request.method !== 'POST' || request.url !== process.env.AF_KIMI_ENDPOINT) {
        throw new Error('The Kimi CLI broker denied this request');
    }
    used = true;
    const body = await request.text();
    if (Buffer.byteLength(body) > Number(process.env.AF_KIMI_REQUEST_LIMIT)) {
        throw new Error('The Kimi CLI request exceeded its byte limit');
    }
    const inputLines = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
    const headers = {};
    for (const name of ['user-agent', 'x-msh-platform', 'x-msh-version', 'x-msh-device-id']) {
        const value = request.headers.get(name);
        if (value !== null) headers[name] = value;
    }
    process.stdout.write('AF_KIMI_REQUEST ' + JSON.stringify({ url: request.url, body, headers }) + '\n');
    try {
        for await (const line of inputLines) {
            const payload = JSON.parse(line);
            if (typeof payload !== 'string') break;
            return new Response(payload, {
                headers: { 'content-type': 'text/event-stream' },
            });
        }
    } finally {
        inputLines.close();
        process.stdin.pause();
    }
    throw new Error('The Kimi CLI broker refused the provider request');
};
