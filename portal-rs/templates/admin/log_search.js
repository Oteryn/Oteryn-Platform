'use strict';

const result = document.getElementById('log-result');
if (result) {
    const expiresAt = Number(result.dataset.expiresAt);
    const status = document.getElementById('log-result-state');
    const controls = document.getElementById('log-search-controls');
    const search = document.getElementById('log-search');
    const empty = document.getElementById('log-search-empty');

    function expire() {
        if (Date.now() < expiresAt) return false;
        search?.removeEventListener('input', filter);
        result.remove();
        status.textContent = status.dataset.expiredLabel;
        return true;
    }

    function filter() {
        if (expire()) return;
        const term = search.value.trim().toLowerCase();
        let found = false;
        for (const row of document.getElementById('log-lines').rows) {
            const matches = Array.from(row.cells,
                cell => cell.textContent.toLowerCase()).some(field => field.includes(term));
            row.hidden = !matches;
            found ||= matches;
        }
        empty.hidden = found;
    }

    if (!expire()) {
        setTimeout(expire, expiresAt - Date.now());
        window.addEventListener('pageshow', expire);
        document.addEventListener('visibilitychange', expire);
        if (controls) {
            search.addEventListener('input', filter);
            controls.hidden = false;
        }
    }
}
