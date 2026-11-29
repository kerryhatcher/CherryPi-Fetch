(function (body) {
    function attr(n, k) { try { return n.getAttribute(k) || ''; } catch (_) { return ''; } }
    function tag(n) { try { return (n.tagName || '').toLowerCase(); } catch (_) { return ''; } }
    function visible(n) {
        try {
            var t = tag(n);
            if (/^(script|style|noscript|template)$/.test(t) || n.hasAttribute('hidden')) return false;
            var s = getComputedStyle(n);
            return s.display !== 'none' && s.visibility !== 'hidden' && s.visibility !== 'collapse';
        } catch (_) { return false; }
    }
    function url(n, key, image) {
        try {
            var raw = attr(n, key); if (!raw.trim()) return '';
            var u = new URL(raw, document.baseURI);
            if (u.protocol !== 'http:' && u.protocol !== 'https:' && !( !image && u.protocol === 'mailto:')) return '';
            if (u.protocol === 'http:' || u.protocol === 'https:') { u.username = ''; u.password = ''; }
            return u.href.replace(/\)/g, '%29').replace(/\(/g, '%28');
        } catch (_) { return ''; }
    }
    function fence(s, min) { var runs = s.match(/`+/g) || []; return '`'.repeat(Math.max(min, 1 + runs.reduce(function (a, b) { return Math.max(a, b.length); }, 0))); }
    function children(n, depth) { var out = ''; try { for (var c = n.firstChild; c; c = c.nextSibling) { try { out += render(c, depth); } catch (_) {} } } catch (_) {} return out; }
    function inline(n, depth) { return children(n, depth).replace(/[\t\r\n ]+/g, ' '); }
    function render(n, depth) {
        if (n.nodeType === 3) return (n.nodeValue || '').replace(/[\t\r\n ]+/g, ' ');
        if (n.nodeType !== 1 || !visible(n)) return '';
        var t = tag(n), x, u;
        if (t === 'br') return '\n';
        if (t === 'hr') return '\n\n---\n\n';
        if (t === 'img') { x = attr(n, 'alt'); u = url(n, 'src', true); return x && u ? '![' + x.replace(/\]/g, '\\]') + '](' + u + ')' : ''; }
        if (t === 'pre') {
            x = n.textContent || ''; x = x.replace(/\r\n?/g, '\n');
            var code = n.querySelector('code'), cls = attr(code || n, 'class'), match = cls.match(/(?:^|\s)language-([\w+-]+)/);
            var f = fence(x, 3); return '\n\n' + f + (match ? match[1] : '') + '\n' + x.replace(/\n$/, '') + '\n' + f + '\n\n';
        }
        if (t === 'table') {
            var rows = n.querySelectorAll('tr'), lines = [];
            for (var i = 0; i < rows.length; i++) { if (!visible(rows[i])) continue; var cells = rows[i].children, line = [];
                for (var j = 0; j < cells.length; j++) if (/^(td|th)$/.test(tag(cells[j])) && visible(cells[j])) line.push(inline(cells[j], depth).trim().replace(/\|/g, '\\|').replace(/\n/g, ' '));
                if (line.length) lines.push('| ' + line.join(' | ') + ' |');
                if (lines.length === 1) lines.push('| ' + line.map(function () { return '---'; }).join(' | ') + ' |');
            } return lines.length ? '\n\n' + lines.join('\n') + '\n\n' : '';
        }
        if (t === 'ul' || t === 'ol') { var result = '', num = parseInt(attr(n, 'start'), 10) || 1;
            for (var c = n.firstElementChild; c; c = c.nextElementSibling) if (tag(c) === 'li' && visible(c)) {
                var content = children(c, depth + 1).trim(); var parts = content.split('\n');
                result += '  '.repeat(depth) + (t === 'ol' ? (num++) + '. ' : '- ') + parts[0] + '\n';
                for (var k = 1; k < parts.length; k++) if (parts[k].trim()) result += parts[k] + '\n';
            } return '\n' + result + '\n'; }
        x = children(n, depth);
        if (t === 'code') { x = (n.textContent || '').replace(/\s+/g, ' '); var tick = fence(x, 1); return tick + (/^`|`$|^ | $/.test(x) ? ' ' + x + ' ' : x) + tick; }
        if (t === 'a') { u = url(n, 'href', false); return u && x.trim() ? '[' + x.trim().replace(/\]/g, '\\]') + '](' + u + ')' : x; }
        if (/^(strong|b|em|i|del|s)$/.test(t)) { var marker = /^(strong|b)$/.test(t) ? '**' : /^(del|s)$/.test(t) ? '~~' : '*'; return x.trim() ? marker + x.trim() + marker : x; }
        if (/^h[1-6]$/.test(t)) return '\n\n' + '#'.repeat(Number(t[1])) + ' ' + x.trim() + '\n\n';
        if (t === 'blockquote') return '\n\n' + x.trim().split('\n').map(function (line) { return '> ' + line; }).join('\n') + '\n\n';
        if (/^(p|div|section|article|main)$/.test(t)) return '\n\n' + x.trim() + '\n\n';
        return x;
    }
    try { return children(body, 0); } catch (_) { return ''; }
})
