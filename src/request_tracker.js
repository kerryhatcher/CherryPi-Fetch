// Servo 0.8 installs user scripts only in the top-level document. Child inline
// requests during parsing and cross-origin frames can escape parent attachment.
(function () {
    var key = Symbol.for('cherrypi.fetch.pendingRequests');
    var completedKey = Symbol.for('cherrypi.fetch.completedRequests');
    var installerKey = Symbol.for('cherrypi.fetch.installTracker');
    var completed = 0;
    try { Object.defineProperty(window, completedKey, { value: function () { return completed; } }); } catch (_) {}
    function install(window) {
    try {
        if (window[key]) return;
        var pending = 0;
        Object.defineProperty(window, key, { value: function () { return pending; } });
        var originalFetch = window.fetch;
        if (typeof originalFetch === 'function') {
            try {
                window.fetch = function () {
                    var result = originalFetch.apply(this, arguments);
                    pending++;
                    var done = false;
                    function finish() { if (!done) { done = true; pending--; completed++; } }
                    try { result.then(finish, finish); } catch (_) { finish(); }
                    return result;
                };
            } catch (_) {}
        }
        // Count active body reads, not unread responses.
        function wrapPromiseMethod(prototype, name) {
            try {
                if (!prototype || typeof prototype[name] !== 'function') return;
                var original = prototype[name];
                prototype[name] = function () {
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
        try {
            var response = window.Response && window.Response.prototype;
            ['text', 'json', 'arrayBuffer', 'blob', 'bytes', 'formData'].forEach(function (name) {
                wrapPromiseMethod(response, name);
            });
        } catch (_) {}
        try {
            wrapPromiseMethod(window.ReadableStreamDefaultReader && window.ReadableStreamDefaultReader.prototype, 'read');
        } catch (_) {}
        var xhr = window.XMLHttpRequest && window.XMLHttpRequest.prototype;
        if (xhr && typeof xhr.send === 'function' && typeof xhr.open === 'function') {
            try {
                var active = new WeakMap();
                var open = xhr.open;
                var send = xhr.send;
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
    function attachFrames() { attach(window, [], 0); }
    try { Object.defineProperty(window, installerKey, { value: attachFrames }); } catch (_) {}
    install(window);
    // Capturing load reaches iframe elements; observe additions before their load.
    try {
        document.addEventListener('load', attachFrames, true);
        new MutationObserver(attachFrames).observe(document, { childList: true, subtree: true });
    } catch (_) {}
    attachFrames();
})();
