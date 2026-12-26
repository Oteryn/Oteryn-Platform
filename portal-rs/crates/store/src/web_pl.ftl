shop = Sklep
coins = Doładuj coiny
history = Saldo i historia
transfer = Przekaż coiny
skip = Przejdź do treści
available = Dostępne coiny
reserved = Zarezerwowane coiny
price = Cena w coinach
quantity = Liczba
character = Identyfikator twojej postaci
world = Identyfikator świata
recipient = Identyfikator konta odbiorcy
amount = Liczba coinów
submit = Potwierdź
confirm = Sprawdź odbiorcę, liczbę i cenę przed potwierdzeniem. Ponowienie tego formularza używa tego samego klucza operacji.
unavailable = Operacja jest niedostępna. Powodzenie nie zostało potwierdzone.
empty = Brak wpisów.
next = Starsze wpisy
date = Data (UTC)
delta = Zmiana dostępnych / zarezerwowanych
operation = Identyfikator operacji
invalid = Sprawdź przesłane wartości.
denied = Operacja jest niedozwolona lub saldo jest niewystarczające.
conflict = Oferta się zmieniła lub klucz operacji został już użyty. Odśwież stronę przed kolejną próbą.
limited = Zbyt wiele prób. Spróbuj ponownie później.
pending = Płatność oczekuje. Coiny zostaną dodane dopiero po zweryfikowanym rozliczeniu. Identyfikator płatności:

checkout = Bank testowy
package = Pakiet
test-banner = TRYB TESTOWY – żadne prawdziwe pieniądze nie są pobierane
test-pay = Zapłać (test)
test-retry-delivery = Ponów zaksięgowanie monet
test-reject = Odrzuć płatność
test-cancel = Anuluj
checkout-pending = Wybierz wynik płatności testowej.
checkout-awaiting-payment = Oczekiwanie na wynik płatności testowej.
checkout-succeeded = Płatność przyjęta, środki zostaną zaksięgowane po przetworzeniu.
checkout-failed = Płatność odrzucona lub anulowana. Nie przyznano coinów.
checkout-refunded = Płatność zwrócona.
checkout-chargeback = Płatność cofnięta w ramach procedury chargeback.
checkout-credited = Płatność przyjęta, coiny zostały zaksięgowane.

coins-label = Coiny
payment-amount = Kwota
own-transfer-label = Twój identyfikator do przelewów
transfer-hint = Poproś odbiorcę o jego identyfikator do przelewów.
top-up-hint = Zostaniesz przekierowany do płatności. Ponowne wysłanie tego formularza nie spowoduje podwójnej płatności.
buy = Kup
coin-count = { $count } { $count ->
    [one] coin
    [few] coiny
   *[many] coinów
    [other] coinów
    }

offer-filter = Identyfikator oferty
offer-filter-hint = Wpisz całość lub część identyfikatora albo zostaw pole puste, aby zobaczyć wszystkie oferty.
apply-filter = Filtruj oferty
offer-results = { $count ->
    [one] { $count } pasująca oferta.
    [few] { $count } pasujące oferty.
   *[other] { $count } pasujących ofert.
}
history-store-purchase = Zakup w sklepie
history-store-reversal = Zwrot ze sklepu
history-transfer = Przelew coinów
history-reserve = Rezerwacja coinów
history-settlement = Rozliczenie coinów na rynku
history-release = Zwolnienie rezerwacji coinów
delivery-reference = Identyfikator operacji dostawy w grze
delivery-pending = Oczekuje na dostawę w grze
delivery-claim-pending = Oczekuje na odbiór w grze
delivery-reopened = Oczekuje na ponowne uzgodnienie po odtworzeniu gry
delivery-delivered = Potwierdzono dostawę w grze
delivery-claimed = Potwierdzono odbiór w grze
delivery-revoked = Wycofano dostawę
delivery-refunded = Odrzucone przez grę, zakup anulowano
delivery-reclaimed = Odzyskano przyznane przedmioty
delivery-review = Dostawa wymaga weryfikacji przez zespół wsparcia
delivery-partial = Częściowo cofnięto dostawę
game-gold = Rozliczenie złota w grze

outgoing-frozen = Wysyłanie monet z tego konta jest zablokowane. Skontaktuj się z pomocą.
outgoing-held = Wysyłanie monet jest wstrzymane do { $until }.

wallet-transferable = Do przekazania
wallet-pending = Oczekujące
wallet-next-maturity = Najbliższe odblokowanie
transferable-immediately = Można przekazać natychmiast
transferable-on = Można przekazać od { $date }
insufficient-funds = Niewystarczające środki.
maturity-refusal = Obecnie możesz przekazać { $transferable }. Jeśli saldo i rezerwacje się nie zmienią, żądaną kwotę będzie można przekazać od { $date }.
wallet-store-spendable = Dostępne do wydania w sklepie
checkout-credited-transferable = Można przekazać od { $date }

op-confirm-title = Potwierdź operację na monetach
op-confirm-detail = { $amount } monet · Odbiorca { $recipient }
op-email-code = Wpisz kod wysłany na zweryfikowany adres e-mail
op-totp-code = Wpisz kod z aplikacji uwierzytelniającej
op-invalid-code = Kod został odrzucony. Sprawdź aktualny kod i spróbuj ponownie.
op-confirm-submit = Potwierdź
gift-code-redeemed = Kod został zrealizowany.
gift-code-refused = Nie udało się zrealizować kodu.

redemption-history = Historia realizacji kodów
redemption-history-empty = Brak zrealizowanych kodów.
redemption-coins = Coiny Oteryn
redemption-premium-days = Dni Premium
redemption-items = Przedmioty
redemption-granted = Przyznano
history-top-up = Doładowanie monet
history-reward = Nagroda
history-staff-grant = Monety przyznane przez zespół
history-capture = Wydanie zarezerwowanych monet
history-debt-settlement = Spłata długu w monetach
history-pass-purchase = Zakup przepustki
history-card-set-purchase = Zakup zestawu kart
history-transfer-reversal = Cofnięcie przelewu
history-market-reversal = Cofnięcie transakcji na rynku
history-adjustment = Korekta salda
history-payment-reversal = Odebranie monet po cofnięciu płatności
history-seller-reversal = Cofnięcie wpływów ze sprzedaży na Bazarze
history-promotion = Promowanie oferty na Bazarze
history-deposit = Kaucja za ofertę na Bazarze
history-deposit-return = Zwrot kaucji z Bazaru
history-restored = Zwrot monet po rozstrzygnięciu sporu
history-refund = Monety oddane w zamian za zwrot pieniędzy
history-refund-return = Zwrot monet po odmowie zwrotu pieniędzy
history-statement = Zestawienie płatności i monet
history-purchase-return = Zwrot monet za zakup
