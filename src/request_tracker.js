// Servo 0.8 installs user scripts only in the top-level document. Child inline
// requests during parsing and cross-origin frames can escape parent attachment.
//
// Detectable: these wrappers are visible to page script. fetch.toString() is
// not native code, and the prototype descriptors change, so bot-detection
// scripts can notice them (see the README's Limitations section).
(function () {
    var key = Symbol.for('cherrypi.fetch.pendingRequests');
    var completedKey = Symbol.for('cherrypi.fetch.completedRequests');
    var installerKey = Symbol.for('cherrypi.fetch.installTracker');
    var completed = 0;
    // Windows this tracker installed itself, with each one's own pending counter.
    // Page script cannot add to either, and no window property is read, so a key
    // a page defines on its own frame is never trusted.
    var installed = new WeakSet();
    var counters = new WeakMap();
    try { Object.defineProperty(window, completedKey, { value: function () { return completed; } }); } catch (_) {}
    function install(window) {
    try {
        if (installed.has(window)) return;
        installed.add(window);
        var pending = 0;
        counters.set(window, function () { return pending; });
        var networkStreams = new WeakSet();
        var networkReaders = new WeakSet();
        var networkResponses = new WeakSet();
        var response = window.Response && window.Response.prototype;
        var bodyGetter = response && Object.getOwnPropertyDescriptor(response, 'body')?.get;
        function responseBody(value) {
            try { return bodyGetter && bodyGetter.call(value); } catch (_) { return null; }
        }
        function markResponse(response) {
            if (response && typeof response === 'object') {
                networkResponses.add(response);
                var body = responseBody(response);
                if (body && typeof body === 'object') networkStreams.add(body);
            }
        }
        var originalFetch = window.fetch;
        if (typeof originalFetch === 'function') {
            try {
                window.fetch = function () {
                    var result = originalFetch.apply(this, arguments);
                    pending++;
                    var done = false;
                    function finish() { if (!done) { done = true; pending--; completed++; } }
                    try { result.then(function (response) { try { markResponse(response); } finally { finish(); } }, finish); } catch (_) { finish(); }
                    return result;
                };
            } catch (_) {}
        }
        // Count active body reads, not unread responses.
        function wrapPromiseMethod(prototype, name, tracked) {
            try {
                if (!prototype || typeof prototype[name] !== 'function') return;
                var original = prototype[name];
                prototype[name] = function () {
                    if (!(typeof tracked === 'function' ? tracked(this) : tracked.has(this))) return original.apply(this, arguments);
                    pending++;
                    var done = false;
                    function finish() { if (!done) { done = true; pending--; completed++; } }
                    try {
                        var result = original.apply(this, arguments);
                        result.then(finish, finish);
                        return result;
                    } catch (error) { finish(); throw error; }
                };
            } catch (_) {}
        }
        function isNetworkResponse(response) {
            var body = responseBody(response);
            return networkResponses.has(response) || (body && networkStreams.has(body));
        }
        try {
            ['text', 'json', 'arrayBuffer', 'blob', 'bytes', 'formData'].forEach(function (name) {
                wrapPromiseMethod(response, name, isNetworkResponse);
            });
        } catch (_) {}
        try {
            if (response && typeof response.clone === 'function') {
                var clone = response.clone;
                response.clone = function () {
                    var tracked = isNetworkResponse(this);
                    var result = clone.apply(this, arguments);
                    if (tracked) {
                        markResponse(this);
                        markResponse(result);
                    }
                    return result;
                };
            }
            var stream = window.ReadableStream && window.ReadableStream.prototype;
            wrapPromiseMethod(stream, 'pipeTo', networkStreams);
            if (stream && typeof stream.pipeThrough === 'function') {
                var pipeThrough = stream.pipeThrough;
                stream.pipeThrough = function () {
                    var result = pipeThrough.apply(this, arguments);
                    if (networkStreams.has(this) && result && typeof result === 'object') networkStreams.add(result);
                    return result;
                };
            }
            if (stream && typeof stream.getReader === 'function') {
                var getReader = stream.getReader;
                stream.getReader = function () {
                    var reader = getReader.apply(this, arguments);
                    if (networkStreams.has(this)) networkReaders.add(reader);
                    return reader;
                };
            }
            if (stream && typeof stream.tee === 'function') {
                var tee = stream.tee;
                stream.tee = function () {
                    var branches = tee.apply(this, arguments);
                    if (networkStreams.has(this)) {
                        networkStreams.add(branches[0]);
                        networkStreams.add(branches[1]);
                    }
                    return branches;
                };
            }
            if (typeof window.ReadableStreamDefaultReader === 'function') {
                window.ReadableStreamDefaultReader = new Proxy(window.ReadableStreamDefaultReader, {
                    construct: function (target, args, newTarget) {
                        var reader = Reflect.construct(target, args, newTarget);
                        if (networkStreams.has(args[0])) networkReaders.add(reader);
                        return reader;
                    }
                });
                try {
                    Object.defineProperty(window.ReadableStreamDefaultReader.prototype, 'constructor', {
                        value: window.ReadableStreamDefaultReader
                    });
                } catch (_) {}
            }
            wrapPromiseMethod(window.ReadableStreamDefaultReader && window.ReadableStreamDefaultReader.prototype, 'read', networkReaders);
        } catch (_) {}
        var xhr = window.XMLHttpRequest && window.XMLHttpRequest.prototype;
        if (xhr && typeof xhr.send === 'function' && typeof xhr.open === 'function') {
            try {
                var active = new WeakMap();
                var open = xhr.open;
                var send = xhr.send;
                var abort = xhr.abort;
                function retire(request, token) {
                    if (!token.done) {
                        token.done = true;
                        if (active.get(request) === token) active.delete(request);
                        pending--;
                        completed++;
                    }
                    request.removeEventListener('loadend', token.finish);
                }
                xhr.open = function () {
                    var token = active.get(this);
                    var result = open.apply(this, arguments);
                    if (token) retire(this, token);
                    return result;
                };
                if (typeof abort === 'function') xhr.abort = function () {
                    var token = active.get(this);
                    var result = abort.apply(this, arguments);
                    if (token) retire(this, token);
                    return result;
                };
                xhr.send = function () {
                    var request = this;
                    var previous = active.get(request);
                    var token = {};
                    token.finish = function () { if (request.readyState === 4) retire(request, token); };
                    request.addEventListener('loadend', token.finish);
                    active.set(request, token);
                    pending++;
                    try {
                        var result = send.apply(request, arguments);
                        if (previous) retire(request, previous);
                        if (request.readyState === 4) retire(request, token);
                        return result;
                    } catch (error) {
                        retire(request, token);
                        if (previous && !previous.done) active.set(request, previous);
                        throw error;
                    }
                };
            } catch (_) {}
        }
    } catch (_) {}
    }
    function attach(win, seen, depth) {
        if (depth > 32 || seen.indexOf(win) !== -1) return;
        seen.push(win);
        try { install(win); } catch (_) {}
        try {
            var frames = win.frames;
            for (var i = 0; i < frames.length; i++) {
                try { attach(frames[i], seen, depth + 1); } catch (_) {}
            }
        } catch (_) {}
    }
    // Sums the counters of tracker-installed frames only, walking the frame tree.
    function trackedPending(win, seen, depth) {
        if (depth > 32 || seen.includes(win)) return 0;
        seen.push(win);
        var total = 0;
        try { if (installed.has(win)) total += counters.get(win)(); } catch (_) {}
        try {
            var frames = Array.prototype.slice.call(win.frames);
            for (var frame of frames) {
                try { total += trackedPending(frame, seen, depth + 1); } catch (_) {}
            }
        } catch (_) {
            // A frame that cannot be read (for example a cross-origin one) has no
            // counter this tracker can trust, so it adds nothing to the total.
        }
        return total;
    }
    function attachFrames() { attach(window, [], 0); }
    try { Object.defineProperty(window, installerKey, { value: attachFrames }); } catch (_) {}
    try { Object.defineProperty(window, key, { value: function () { return trackedPending(window, [], 0); } }); } catch (_) {}
    install(window);
    // Capturing load reaches iframe elements; observe additions before their load.
    try {
        document.addEventListener('load', attachFrames, true);
        new MutationObserver(attachFrames).observe(document, { childList: true, subtree: true });
    } catch (_) {}
    attachFrames();
})();
