'use strict';

const controls = document.getElementById('log-search-controls');
if (controls) {
    const search = document.getElementById('log-search');
    const empty = document.getElementById('log-search-empty');
    const rows = Array.from(document.getElementById('log-lines').rows, row => ({
        row,
        fields: Array.from(row.cells, cell => cell.textContent.toLowerCase()),
    }));

    search.addEventListener('input', () => {
        const term = search.value.trim().toLowerCase();
        let found = false;
        for (const { row, fields } of rows) {
            const matches = fields.some(field => field.includes(term));
            row.hidden = !matches;
            found ||= matches;
        }
        empty.hidden = found;
    });
    controls.hidden = false;
}
