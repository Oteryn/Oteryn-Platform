for (const button of document.querySelectorAll("[data-countdown]")) {
    button.addEventListener("click", () => {
        const countdown = button.form.elements.namedItem("countdown_seconds");
        countdown.value = button.dataset.countdown;
    });
}
for (const input of document.querySelectorAll("[data-max-chars]")) {
    const output = document.getElementById(input.getAttribute("aria-describedby")).querySelector("output");
    const update = () => {
        const length = Array.from(input.value).length;
        output.value = length;
        input.setCustomValidity(length > Number(input.dataset.maxChars) ? input.dataset.tooLong : "");
    };
    input.addEventListener("input", update);
    update();
}
