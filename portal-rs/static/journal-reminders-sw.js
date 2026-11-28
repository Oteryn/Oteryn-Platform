"use strict";

self.addEventListener("push", event => {
    const reference = event.data?.text();
    if (!reference || !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(reference)) return;
    const pl = self.navigator.language.startsWith("pl");
    event.waitUntil(self.registration.showNotification(
        pl ? "Przypomnienie Oteryn" : "Oteryn reminder",
        {
            body: pl ? "Otwórz dziennik, aby sprawdzić aktualne informacje." : "Open your journal to see current information.",
            tag: reference,
        },
    ));
});

self.addEventListener("notificationclick", event => {
    event.notification.close();
    const lang = self.navigator.language.startsWith("pl") ? "pl" : "en";
    event.waitUntil(self.clients.openWindow(`/${lang}/account/journal`));
});
