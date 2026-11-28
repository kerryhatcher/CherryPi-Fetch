// Servo installs user scripts for each document. Keep the counter private and
// expose only a non-enumerable reader for the snapshot script.
(function () {
    var key = Symbol.for('cherrypi.fetch.pendingRequests');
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
                    function finish() { if (!done) { done = true; pending--; } }
                    try { result.then(finish, finish); } catch (_) { finish(); }
                    return result;
                };
            } catch (_) {}
        }
        var xhr = window.XMLHttpRequest && window.XMLHttpRequest.prototype;
        if (xhr && typeof xhr.send === 'function') {
            try {
                var send = xhr.send;
                xhr.send = function () {
                    var request = this;
                    var done = false;
                    function finish() {
                        if (!done) {
                            done = true;
                            pending--;
                            request.removeEventListener('loadend', finish);
                        }
                    }
                    request.addEventListener('loadend', finish);
                    pending++;
                    try {
                        var result = send.apply(request, arguments);
                        // Synchronous requests may finish before send returns.
                        if (request.readyState === 4) finish();
                        return result;
                    } catch (error) { finish(); throw error; }
                };
            } catch (_) {}
        }
    } catch (_) {}
})();
