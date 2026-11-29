# Informacja o plikach cookie Oteryn

**DRAFT - requires legal review**

**Status** — projekt (nieopublikowany).

## Kto zapisuje pliki cookie

Operatorem Oteryn jest [OPERATOR NAME/ADDRESS]. W razie pytań skontaktuj się z nami pod adresem {{PRIVACY CONTACT}}. Wykaz obejmuje pliki cookie zapisywane przez aplikację portalu na jej własnym hoście.

- **`__Host-oteryn_session`**. Utrzymuje sesję przeglądarki i zalogowanie oraz wspiera ochronę formularzy. Portal wykorzystuje w formularzach token powiązany z sesją w celu ochrony przed CSRF. Plik sesyjny. Portal nie ustawia daty wygaśnięcia ani maksymalnego czasu ważności aktywnego pliku. Sesja wygasa niezależnie po stronie serwera. Domyślnie wygasa po 45 minutach bezczynności i trwa maksymalnie 24 godziny.
- **`__Host-oteryn_mfa_device`**. Pozwala rozpoznać przeglądarkę, którą zdecydujesz się zapamiętać podczas logowania z MFA, jeśli funkcja jest dostępna. 30 dni.
- **`portal_language`**. Zapamiętuje język wybrany za pomocą przełącznika języka portalu. 365 dni.
- **`__Host-oteryn_events_zone`**. Zapamiętuje strefę czasową kalendarza wydarzeń po zapisaniu ustawienia. 365 dni.

Portal zapisuje te pliki z atrybutami `Secure`, `HttpOnly`, `SameSite=Lax` i `Path=/`. Plik sesyjny jest potrzebny do funkcji wymagających sesji. Ustawienia zapamiętanego urządzenia, języka i kalendarza są zapisywane, gdy korzystasz z tych opcji.

## Zarządzanie plikami cookie

Możesz usuwać lub blokować pliki cookie w przeglądarce. Zablokowanie pliku sesyjnego może uniemożliwić zalogowanie i używanie chronionych formularzy. Usunięcie pliku preferencji usuwa zapisane ustawienie z danej przeglądarki. Strona płatności Stripe Checkout oraz usługi sieciowe Cloudflare mogą używać plików cookie zgodnie ze swoimi ustawieniami. Ich role opisuje Polityka prywatności.
