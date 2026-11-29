(function (body) {
    function attr(n, k) { try { return n.getAttribute(k) || ''; } catch (_) { return ''; } }
    function tag(n) { try { return (n.tagName || '').toLowerCase(); } catch (_) { return ''; } }
    function allowed(n) {
        try { return !/^(script|style|noscript|template)$/.test(tag(n)) && !n.hasAttribute('hidden') && getComputedStyle(n).display !== 'none'; }
        catch (_) { return false; }
    }
    function visible(n) {
        try { var v = getComputedStyle(n).visibility; return v !== 'hidden' && v !== 'collapse'; }
        catch (_) { return false; }
    }
    function escapeText(s) { return s.replace(/[\\\[\]]/g, '\\$&'); }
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
    function walk(n, fn) {
        var out = '', nodes = n.childNodes;
        for (var i = 0; i < nodes.length; i++) { try { out += fn(nodes[i]); } catch (_) {} }
        return out;
    }
    function children(n, depth) { return walk(n, function (c) { return render(c, depth); }); }
    function codeText(n) {
        if (n.nodeType === 3) return visible(n.parentElement) ? (n.nodeValue || '') : '';
        if (n.nodeType !== 1 || !allowed(n)) return '';
        return walk(n, codeText);
    }
    function inline(n, depth) { return children(n, depth); }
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
            var rows = n.querySelectorAll('tr'), lines = [];
            for (var i = 0; i < rows.length; i++) { var row = rows[i], ancestor = row, show = true;
                while (ancestor && ancestor !== n) { if (!allowed(ancestor)) { show = false; break; } ancestor = ancestor.parentElement; }
                if (!show) continue; var cells = row.children, line = [], hasVisible = false;
                for (var j = 0; j < cells.length; j++) if (/^(td|th)$/.test(tag(cells[j])) && allowed(cells[j])) {
                    var cellText = inline(cells[j], depth).trim().replace(/\|/g, '\\|').replace(/\n/g, ' ');
                    line.push(cellText);
                    if (visible(cells[j]) || cellText.length > 0) hasVisible = true;
                }
                if (!line.length || !hasVisible) continue;
                lines.push('| ' + line.join(' | ') + ' |'); if (lines.length === 1) lines.push('| ' + line.map(function () { return '---'; }).join(' | ') + ' |');
            } return lines.length ? '\n\n' + lines.join('\n') + '\n\n' : '';
        }
        if (!visible(n)) return children(n, depth);
        if (t === 'br') return '\n';
        if (t === 'hr') return '\n\n---\n\n';
        if (t === 'img') { x = escapeText(attr(n, 'alt')); u = url(n, 'src', true); return x && u ? '![' + x + '](' + u + ')' : ''; }
        if (t === 'ul' || t === 'ol') { var result = '', num = parseInt(attr(n, 'start'), 10) || 1;
            walk(n, function (c) { if (tag(c) !== 'li' || !allowed(c)) return ''; var marker = t === 'ol' ? (num++) + '. ' : '- ';
                var content = children(c, depth + 1).trim(), parts = content.split('\n'), indent = ' '.repeat(marker.length);
                result += marker + parts[0] + '\n';
                for (var k = 1; k < parts.length; k++) result += indent + parts[k] + '\n';
                return '';
            }); return '\n' + result + '\n'; }
        if (t === 'code') { x = codeText(n).replace(/[\t\r\n]/g, ' '); var tick = fence(x, 1); return tick + (/^`|`$|^ | $/.test(x) ? ' ' + x + ' ' : x) + tick; }
        x = children(n, depth);
        if (t === 'a') { u = url(n, 'href', false); return u && x.trim() ? '[' + x.trim() + '](' + u + ')' : x; }
        if (/^(strong|b|em|i|del|s)$/.test(t)) { var marker = /^(strong|b)$/.test(t) ? '**' : /^(del|s)$/.test(t) ? '~~' : '*'; return x.trim() ? marker + x.trim() + marker : x; }
        if (/^h[1-6]$/.test(t)) return '\n\n' + '#'.repeat(Number(t[1])) + ' ' + x.trim() + '\n\n';
        if (t === 'blockquote') return '\n\n' + x.trim().split('\n').map(function (line) { return '> ' + line; }).join('\n') + '\n\n';
        if (/^(p|div|section|article|main)$/.test(t)) return '\n\n' + x.trim() + '\n\n';
        return x;
    }
    if (!allowed(body)) return '';
    return children(body, 0);
})
