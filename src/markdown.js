(function (body) {
    // One conversion reads each element's computed style at most once: allowed()
    // and visible() both ask for it, and text nodes ask for their parent's.
    var styles = new Map();
    function style(n) {
        var s = styles.get(n);
        if (!s) { s = getComputedStyle(n); styles.set(n, s); }
        return s;
    }
    function attr(n, k) { try { return n.getAttribute(k) || ''; } catch (_) { return ''; } }
    function tag(n) { try { return (n.tagName || '').toLowerCase(); } catch (_) { return ''; } }
    function allowed(n) {
        try { return !/^(script|style|noscript|template)$/.test(tag(n)) && !n.hasAttribute('hidden') && style(n).display !== 'none'; }
        catch (_) { return false; }
    }
    function visible(n) {
        try { var v = style(n).visibility; return v !== 'hidden' && v !== 'collapse'; }
        catch (_) { return false; }
    }
    function escapeText(s) { return s.replace(/[\\*_`\[\]<>~#]/g, '\\$&'); }
    // Split leading and trailing whitespace away from the core, so emphasis
    // markers can hug the core instead of eating boundary spaces. Returns
    // null when there is no core (the string is empty or all whitespace).
    function trimParts(s) { var m = /^(\s*)([\s\S]*?)(\s*)$/.exec(s); return m && m[2] ? [m[1], m[2], m[3]] : null; }
    function url(n, key, image) {
        try {
            var raw = attr(n, key); if (!raw.trim()) return '';
            var u = new URL(raw, document.baseURI);
            if (u.protocol !== 'http:' && u.protocol !== 'https:' && !(!image && u.protocol === 'mailto:')) return '';
            if (u.protocol === 'http:' || u.protocol === 'https:') { u.username = ''; u.password = ''; }
            return u.href.replace(/\)/g, '%29').replace(/\(/g, '%28');
        } catch (_) { return ''; }
    }
    function fence(s, min) { var runs = s.match(/`+/g) || []; return '`'.repeat(Math.max(min, 1 + runs.reduce(function (a, b) { return Math.max(a, b.length); }, 0))); }
    // Plain concatenation of the rendered child pieces. Code text uses this
    // so whitespace inside <pre>/<code> is never rewritten.
    function walk(n, fn) {
        var out = '', nodes = n.childNodes;
        for (var i = 0; i < nodes.length; i++) { try {
            var piece = fn(nodes[i]);
            if (piece) out += piece;
        } catch (_) {} }
        return out;
    }
    function children(n, depth) {
        var out = '', nodes = n.childNodes;
        for (var i = 0; i < nodes.length; i++) { try {
            var piece = render(nodes[i], depth);
            if (!piece) continue;
            // Inline elements move their boundary whitespace outside their
            // markers, which can sit next to a text node that already ends in
            // a space; collapse plain space runs across sibling boundaries
            // (never across newlines, so block breaks are untouched). Code
            // text never renders through here, so <code> keeps its spacing.
            if (/[\t ]$/.test(out) && /^[\t ]/.test(piece)) out = out.replace(/[\t ]+$/, '');
            out += piece;
        } catch (_) {} }
        return out;
    }
    function codeText(n) {
        if (n.nodeType === 3) return visible(n.parentElement) ? (n.nodeValue || '') : '';
        if (n.nodeType !== 1 || !allowed(n)) return '';
        return walk(n, codeText);
    }
    function inline(n, depth) { return children(n, depth); }
    function trimBlock(s) {
        s = s.replace(/[\t\r ]+$/, '');
        while (s.endsWith('\n')) {
            var count = 0, i = s.length - 2;
            while (i >= 0 && s[i--] === '\\') count++;
            s = s.slice(0, count % 2 === 1 ? -2 : -1);
            s = s.replace(/[\t\r ]+$/, '');
        }
        return s.trim();
    }
    function render(n, depth) {
        if (n.nodeType === 3) return visible(n.parentElement) ? escapeText((n.nodeValue || '').replace(/[\t\r\n ]+/g, ' ')) : '';
        if (n.nodeType !== 1 || !allowed(n)) return '';
        var t = tag(n), x, u;
        if (t === 'pre') {
            x = codeText(n).replace(/\r\n?/g, '\n');
            if (!visible(n) && !x) return '';
            var code = n.querySelector('code'), cls = attr(code || n, 'class'), match = cls.match(/(?:^|\s)language-([\w+-]+)/);
            var f = fence(x, 3); return '\n\n' + f + (match ? match[1] : '') + '\n' + x.replace(/\n$/, '') + '\n' + f + '\n\n';
        }
        if (t === 'table') {
            var rows = n.querySelectorAll('tr'), renderedRows = [], maxCols = 0, lines = [];
            for (var i = 0; i < rows.length; i++) { var row = rows[i], ancestor = row, show = true;
                while (ancestor && ancestor !== n) { if (!allowed(ancestor)) { show = false; break; } ancestor = ancestor.parentElement; }
                if (!show) continue; var cells = row.children, line = [], hasVisible = false;
                for (var j = 0; j < cells.length; j++) if (/^(td|th)$/.test(tag(cells[j])) && allowed(cells[j])) {
                    // A <br> leaves a hard-break backslash before the newline;
                    // inside a table row that break becomes a plain space.
                    var cellText = inline(cells[j], depth).replace(/\\\n/g, ' ').trim().replace(/\n/g, ' ').replace(/\|/g, '\\|');
                    line.push(cellText);
                    var colspan = parseInt(attr(cells[j], 'colspan'), 10);
                    if (!isNaN(colspan) && colspan > 1) {
                        for (var span = 1; span < Math.min(colspan, 100); span++) line.push('');
                    }
                    if (visible(cells[j]) || cellText.length > 0) hasVisible = true;
                }
                if (!line.length || !hasVisible) continue;
                renderedRows.push(line); maxCols = Math.max(maxCols, line.length);
            }
            for (var r = 0; r < renderedRows.length; r++) {
                while (renderedRows[r].length < maxCols) renderedRows[r].push('');
                lines.push('| ' + renderedRows[r].join(' | ') + ' |');
                if (r === 0) lines.push('| ' + renderedRows[r].map(function () { return '---'; }).join(' | ') + ' |');
            } return lines.length ? '\n\n' + lines.join('\n') + '\n\n' : '';
        }
        if (!visible(n)) return children(n, depth);
        // A trailing backslash keeps the break explicit after trailing
        // whitespace on the line is trimmed (CommonMark hard line break).
        if (t === 'br') return '\\\n';
        if (t === 'hr') return '\n\n---\n\n';
        if (t === 'img') { x = escapeText(attr(n, 'alt')); u = url(n, 'src', true); return x && u ? '![' + x + '](' + u + ')' : ''; }
        if (t === 'ul' || t === 'ol') { var result = '';
            var parsed = parseInt(attr(n, 'start'), 10), num = isNaN(parsed) || parsed < 0 ? 1 : parsed;
            walk(n, function (c) { if (tag(c) !== 'li' || !allowed(c)) return ''; var marker = t === 'ol' ? (num++) + '. ' : '- ';
                var content = trimBlock(children(c, depth + 1)), parts = content.split('\n'), indent = ' '.repeat(marker.length);
                result += marker + parts[0] + '\n';
                for (var k = 1; k < parts.length; k++) result += indent + parts[k] + '\n';
                return '';
            }); return '\n' + result + '\n'; }
        if (t === 'code') { x = codeText(n).replace(/[\t\r\n]/g, ' '); var tick = fence(x, 1); return tick + (/^`|`$|^ | $/.test(x) ? ' ' + x + ' ' : x) + tick; }
        x = children(n, depth);
        var ws = trimParts(x);
        if (t === 'a') { u = url(n, 'href', false); return ws && u ? ws[0] + '[' + ws[1] + '](' + u + ')' + ws[2] : x; }
        if (/^(strong|b|em|i|del|s)$/.test(t)) { var marker = /^(strong|b)$/.test(t) ? '**' : /^(del|s)$/.test(t) ? '~~' : '*'; return ws ? ws[0] + marker + ws[1] + marker + ws[2] : x; }
        if (/^h[1-6]$/.test(t)) return '\n\n' + '#'.repeat(Number(t[1])) + ' ' + trimBlock(x) + '\n\n';
        if (t === 'blockquote') return '\n\n' + trimBlock(x).split('\n').map(function (line) { return '> ' + line; }).join('\n') + '\n\n';
        if (/^(p|div|section|article|main|dl|dt|dd)$/.test(t)) return '\n\n' + trimBlock(x) + '\n\n';
        return x;
    }
    if (!allowed(body)) return '';
    return children(body, 0);
})
