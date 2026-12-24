-- Answers to common player questions, published only for slugs without a page.
-- The first history entry is stored with each edition, so it can be restored.
WITH editions(slug, en_title, en_body, pl_title, pl_body) AS (
    VALUES
    ('faq-account-create', 'How do I create an account?', $en$
Open [Create account](/en/register), enter your email address and choose a password of at least 10 characters. We then send you a message with a link. Open it to confirm the address.

Use an address that you can always reach. Password resets and security notices go there. When the account is ready, follow [Getting started](/en/start).
$en$, 'Jak założyć konto?', $pl$
Otwórz [Załóż konto](/pl/register), podaj adres e-mail i wybierz hasło mające co najmniej 10 znaków. Wyślemy Ci wiadomość z linkiem. Otwórz go, aby potwierdzić adres.

Podaj adres, do którego zawsze masz dostęp. Na niego wysyłamy linki do zmiany hasła i powiadomienia o bezpieczeństwie. Gdy konto będzie gotowe, przejdź do [Pierwszych kroków](/pl/start).
$pl$),
    ('faq-account-password-change', 'How do I change my password?', $en$
Sign in and open [Account security](/en/account/security). Enter your current password and then the new one twice. It needs at least 10 characters, and passwords known from data leaks are refused.

If you do not remember the current password, use [Forgot password](/en/forgot-password). The link in the message works for 60 minutes. If it has expired, ask for a new one.
$en$, 'Jak zmienić hasło?', $pl$
Zaloguj się i otwórz [Bezpieczeństwo konta](/pl/account/security). Podaj obecne hasło, a potem dwa razy nowe. Musi mieć co najmniej 10 znaków, a hasła znane z wycieków danych są odrzucane.

Jeśli nie pamiętasz obecnego hasła, użyj opcji [Nie pamiętam hasła](/pl/forgot-password). Link z wiadomości działa przez 60 minut. Jeśli wygasł, poproś o nowy.
$pl$),
    ('faq-account-email-change', 'How do I change my email address?', $en$
Sign in and open [Email security](/en/account/security/email). Enter the new address, your current password and, if you use them, your authenticator code or recovery key. The change takes effect after you confirm the new address.

On the same page you can add a backup email address. After a change, the address cannot be changed again for 72 hours. This protects your account if someone else gets into it.
$en$, 'Jak zmienić adres e-mail?', $pl$
Zaloguj się i otwórz [Bezpieczeństwo adresu e-mail](/pl/account/security/email). Podaj nowy adres, obecne hasło oraz, jeśli z nich korzystasz, kod z aplikacji uwierzytelniającej lub klucz odzyskiwania. Zmiana zacznie obowiązywać, gdy potwierdzisz nowy adres.

Na tej samej stronie możesz dodać zapasowy adres e-mail. Po zmianie adresu nie można go zmienić ponownie przez 72 godziny. Chroni to konto, gdyby ktoś przejął do niego dostęp.
$pl$),
    ('faq-account-email-lost', 'I can no longer open my mailbox. What can I do?', $en$
If you still know your password, sign in and set a new address in [Email security](/en/account/security/email).

If you cannot sign in but have an active recovery key, use [Account recovery with a key](/en/recovery-key). You will need the email address of the account, the key and a new password.

Without the password and the recovery key we may be unable to confirm that the account is yours. That is why it is worth creating a recovery key and adding a backup address in advance.
$en$, 'Nie mam już dostępu do skrzynki e-mail. Co mogę zrobić?', $pl$
Jeśli pamiętasz hasło, zaloguj się i ustaw nowy adres na stronie [Bezpieczeństwo adresu e-mail](/pl/account/security/email).

Jeśli nie możesz się zalogować, ale masz aktywny klucz odzyskiwania, skorzystaj z [odzyskiwania konta kluczem](/pl/recovery-key). Potrzebujesz adresu e-mail konta, klucza i nowego hasła.

Bez hasła i klucza odzyskiwania możemy nie być w stanie potwierdzić, że konto należy do Ciebie. Dlatego warto wcześniej utworzyć klucz odzyskiwania i dodać zapasowy adres.
$pl$),
    ('faq-account-two-factor', 'How do I turn on two-factor authentication?', $en$
Sign in and open [Two-factor authentication](/en/mfa). Scan the code with an authenticator app on your phone and enter the code that the app shows. Save the recovery codes that you receive and keep them away from the phone.

From then on, signing in needs your password and a code. On your own device you can choose to trust it for 30 days. You can also sign in with a [passkey](/en/account/passkeys).
$en$, 'Jak włączyć uwierzytelnianie dwuskładnikowe?', $pl$
Zaloguj się i otwórz [Uwierzytelnianie dwuskładnikowe](/pl/mfa). Zeskanuj kod aplikacją uwierzytelniającą w telefonie i wpisz kod, który pokaże aplikacja. Zapisz otrzymane kody odzyskiwania i trzymaj je w innym miejscu niż telefon.

Od tej chwili do logowania potrzebne są hasło i kod. Własne urządzenie możesz oznaczyć jako zaufane na 30 dni. Możesz też logować się [kluczem dostępu](/pl/account/passkeys).
$pl$),
    ('faq-account-authenticator-lost', 'I lost my phone or my authenticator app. How do I sign in?', $en$
Enter one of your recovery codes instead of the code from the app. Each recovery code works once. After signing in, open [Two-factor authentication](/en/mfa) and connect the app on your new device.

If you have no recovery codes left, use [Account recovery with a key](/en/recovery-key), provided you created a recovery key earlier. If you still have a device on which you are signed in, you can also ask for help in [a support ticket](/en/support/tickets/create). Never send us passwords or codes.
$en$, 'Nie mam już telefonu lub aplikacji uwierzytelniającej. Jak się zalogować?', $pl$
Zamiast kodu z aplikacji wpisz jeden z kodów odzyskiwania. Każdy działa tylko raz. Po zalogowaniu otwórz [Uwierzytelnianie dwuskładnikowe](/pl/mfa) i połącz aplikację na nowym urządzeniu.

Jeśli nie masz już kodów odzyskiwania, skorzystaj z [odzyskiwania konta kluczem](/pl/recovery-key), o ile wcześniej utworzono taki klucz. Jeśli na innym urządzeniu nadal trwa Twoja sesja, możesz też poprosić o pomoc w [zgłoszeniu](/pl/support/tickets/create). Nigdy nie wysyłaj nam haseł ani kodów.
$pl$),
    ('faq-account-recovery-key', 'What is a recovery key and how do I get one?', $en$
A recovery key lets you set a new password when other ways into your account fail. Create it on the [Recovery key](/en/account/recovery-key) page.

The key is shown only once. Write it down and enter it again within one hour to activate it. It can be used only once, so create a new one after using it. Do not keep it in the same mailbox that protects your account.

A recovery key is different from the recovery codes. The codes only replace the code from your authenticator app.
$en$, 'Czym jest klucz odzyskiwania i jak go utworzyć?', $pl$
Klucz odzyskiwania pozwala ustawić nowe hasło, gdy zawiodą inne sposoby dostępu do konta. Utworzysz go na stronie [Klucz odzyskiwania](/pl/account/recovery-key).

Klucz pokazujemy tylko raz. Zapisz go i wpisz ponownie w ciągu godziny, aby go aktywować. Można go użyć tylko raz, więc po użyciu utwórz nowy. Nie przechowuj go w tej samej skrzynce, która chroni konto.

Klucz odzyskiwania to nie to samo co kody odzyskiwania. Kody zastępują tylko kod z aplikacji uwierzytelniającej.
$pl$),
    ('faq-account-hacked', 'Someone else got into my account. What should I do?', $en$
1. Check your computer for malware and secure your mailbox first, because it can be used to reset your password.
2. [Change your password](/en/account/security). If you can no longer sign in, use [Forgot password](/en/forgot-password) or your [recovery key](/en/recovery-key).
3. Open [Account sessions](/en/account/sessions) and sign out all other sessions.
4. Turn on [two-factor authentication](/en/mfa) and create a new recovery key.
5. Describe what happened in [a support ticket](/en/support/tickets/create). Give the time, the characters affected and what is missing.

For privacy reasons we do not share information about the other person.
$en$, 'Ktoś przejął dostęp do mojego konta. Co zrobić?', $pl$
1. Sprawdź komputer pod kątem złośliwego oprogramowania i najpierw zabezpiecz skrzynkę e-mail, bo można przez nią zmienić hasło do konta.
2. [Zmień hasło](/pl/account/security). Jeśli nie możesz się już zalogować, użyj opcji [Nie pamiętam hasła](/pl/forgot-password) lub [klucza odzyskiwania](/pl/recovery-key).
3. Otwórz [Sesje konta](/pl/account/sessions) i wyloguj wszystkie pozostałe sesje.
4. Włącz [uwierzytelnianie dwuskładnikowe](/pl/mfa) i utwórz nowy klucz odzyskiwania.
5. Opisz zdarzenie w [zgłoszeniu do pomocy](/pl/support/tickets/create). Podaj czas, postacie, których to dotyczy, i czego brakuje.

Ze względu na prywatność nie udostępniamy informacji o drugiej osobie.
$pl$),
    ('faq-account-safety', 'How do I keep my account safe?', $en$
- Use a password that you do not use anywhere else.
- Turn on [two-factor authentication](/en/mfa) and create a [recovery key](/en/account/recovery-key).
- Protect your mailbox with a strong, separate password.
- Do not share your account. Support never asks for your password, codes or recovery key.
- Download the client only from our [download page](/en/download).
- Check the address in your browser before you sign in, especially after opening a link from a message or chat.
- Look at your [account sessions](/en/account/sessions) from time to time and sign out devices you do not recognise.
$en$, 'Jak zadbać o bezpieczeństwo konta?', $pl$
- Używaj hasła, którego nie masz nigdzie indziej.
- Włącz [uwierzytelnianie dwuskładnikowe](/pl/mfa) i utwórz [klucz odzyskiwania](/pl/account/recovery-key).
- Zabezpiecz skrzynkę e-mail osobnym, silnym hasłem.
- Nie udostępniaj konta innym. Pomoc nigdy nie prosi o hasło, kody ani klucz odzyskiwania.
- Pobieraj klienta tylko z naszej [strony pobierania](/pl/download).
- Przed zalogowaniem sprawdź adres w przeglądarce, zwłaszcza po otwarciu linku z wiadomości lub czatu.
- Co pewien czas zaglądaj do [sesji konta](/pl/account/sessions) i wylogowuj urządzenia, których nie znasz.
$pl$),
    ('faq-account-delete', 'How do I delete my account?', $en$
When account deletion is available, you will find it on the [Account privacy](/en/account/privacy) page. You confirm it with your password. If you do not see it there, send us [a support ticket](/en/support/tickets/create) from the account you want to close.

Deletion starts with a waiting period, during which you can cancel it. Finish open trades and other pending operations first, because they can block the request. We keep the records that the law or accounting requires.

You can [download your account data](/en/account/privacy/export) beforehand.
$en$, 'Jak usunąć konto?', $pl$
Gdy usuwanie konta jest dostępne, znajdziesz je na stronie [Prywatność konta](/pl/account/privacy). Potwierdzasz je hasłem. Jeśli nie widzisz tam tej opcji, wyślij nam [zgłoszenie](/pl/support/tickets/create) z konta, które chcesz zamknąć.

Usuwanie zaczyna się od okresu oczekiwania, w którym możesz je anulować. Najpierw zakończ otwarte transakcje i inne trwające operacje, bo mogą zablokować wniosek. Zachowujemy dane, których wymagają przepisy lub księgowość.

Wcześniej możesz [pobrać dane swojego konta](/pl/account/privacy/export).
$pl$),
    ('faq-character-create', 'How do I create a character and which names are allowed?', $en$
Open [Create character](/en/account/characters/new), then choose a name, sex, vocation and world.

A name has 3 to 29 letters and one to three words of 2 to 15 letters each. Only the letters A–Z are allowed, without digits or accents. Staff titles and other protected words are reserved. Offensive names break the [community rules](/en/rules).
$en$, 'Jak utworzyć postać i jakie imiona są dozwolone?', $pl$
Otwórz [Utwórz postać](/pl/account/characters/new), a następnie wybierz imię, płeć, profesję i świat.

Imię ma od 3 do 29 liter i składa się z jednego do trzech słów po 2–15 liter. Dozwolone są tylko litery A–Z, bez cyfr i polskich znaków. Tytuły obsługi i inne chronione słowa są zarezerwowane. Obraźliwe imiona naruszają [zasady społeczności](/pl/rules).
$pl$),
    ('faq-character-name-taken', 'Why is a name refused although I cannot find such a character?', $en$
The name may belong to a character whose owner limited what the profile shows. It may also have been released recently: after a name change, the old name stays reserved for 30 days. Reserved words are refused as well.

We do not hand over names that are in use. Try another spelling or check again later.
$en$, 'Dlaczego imię jest odrzucane, choć nie widzę takiej postaci?', $pl$
Imię może należeć do postaci, której właściciel ograniczył widoczność profilu. Mogło też zostać niedawno zwolnione: po zmianie imienia stare pozostaje zarezerwowane przez 30 dni. Odrzucane są również słowa zastrzeżone.

Nie przekazujemy imion, które są w użyciu. Spróbuj innej pisowni albo sprawdź ponownie później.
$pl$),
    ('faq-character-services', 'How do I rename, transfer or delete a character?', $en$
Open your character in the account panel and choose its services. The page shows what is available for that character now: a name change, a world transfer, a sex change or deletion.

A name change and a world transfer are paid with coins, and you see the price before you confirm. You confirm each request with your password and the game carries it out. A deleted character can be restored until the date shown on the page.

The character cannot be on sale at the time. If a service is not listed, it is not available at the moment.
$en$, 'Jak zmienić imię postaci, przenieść ją lub usunąć?', $pl$
Otwórz swoją postać w panelu konta i przejdź do jej usług. Strona pokazuje, co jest teraz dostępne dla tej postaci: zmiana imienia, przeniesienie na inny świat, zmiana płci lub usunięcie.

Za zmianę imienia i przeniesienie płacisz coinami, a cenę widzisz przed potwierdzeniem. Każdą operację potwierdzasz hasłem, a wykonuje ją gra. Usuniętą postać można przywrócić do daty podanej na stronie.

Postać nie może być w tym czasie wystawiona na sprzedaż. Jeśli jakiejś usługi nie ma na liście, jest obecnie niedostępna.
$pl$),
    ('faq-character-privacy', 'Can I hide information about my characters?', $en$
Yes. In the profile settings of each character you decide what other players see, and you can write a public comment of up to 500 characters.

On the [Account privacy](/en/account/privacy) page you decide whether others can see that your characters belong to one account, and whether your status is public.
$en$, 'Czy mogę ukryć informacje o swoich postaciach?', $pl$
Tak. W ustawieniach profilu każdej postaci wybierasz, co widzą inni gracze. Możesz tam też wpisać publiczny komentarz do 500 znaków.

Na stronie [Prywatność konta](/pl/account/privacy) decydujesz, czy inni widzą, że Twoje postacie należą do jednego konta, oraz czy Twój status jest publiczny.
$pl$),
    ('faq-bazaar-sell', 'How do I sell a character?', $en$
When character auctions are open, choose the character in the Character bazaar and set the price and the length of the auction, from 1 to 14 days.

You need a confirmed email address, two-factor authentication and your password. The character is locked in the game while it is on sale. A character that you bought can be sold again after 30 days.

The commission is 10% for sales in coins and 2.5% for sales in gold. If a listing deposit applies, you see it before you confirm. It is returned when the character is sold and may be kept if you cancel or nobody buys it.
$en$, 'Jak sprzedać postać?', $pl$
Gdy aukcje postaci są otwarte, wybierz postać na Bazarze postaci i ustaw cenę oraz czas trwania aukcji, od 1 do 14 dni.

Potrzebujesz potwierdzonego adresu e-mail, uwierzytelniania dwuskładnikowego i hasła. Na czas sprzedaży postać jest zablokowana w grze. Kupioną postać można sprzedać ponownie po 30 dniach.

Prowizja wynosi 10% przy sprzedaży za coiny i 2,5% przy sprzedaży za złoto. Jeśli obowiązuje kaucja, zobaczysz ją przed potwierdzeniem. Oddajemy ją po sprzedaży postaci, a możemy zatrzymać, gdy anulujesz aukcję lub nikt nie kupi postaci.
$pl$),
    ('faq-bazaar-bid', 'How does bidding for a character work?', $en$
Enter the highest amount that you want to pay. The whole amount is reserved, so it must be available when you bid. Each new bid must be at least 1% higher than the current one.

A bid in the last 5 minutes extends the auction by 5 minutes. You cannot bid on your own character. If someone else wins, your reserved amount is released.

Think before you confirm: a bid is binding and cannot be withdrawn.
$en$, 'Jak działa licytacja postaci?', $pl$
Podaj najwyższą kwotę, jaką chcesz zapłacić. Rezerwujemy ją w całości, więc musi być dostępna w chwili licytacji. Każda kolejna oferta musi być wyższa od obecnej o co najmniej 1%.

Oferta złożona w ostatnich 5 minutach przedłuża aukcję o 5 minut. Nie można licytować własnej postaci. Jeśli wygra ktoś inny, zarezerwowana kwota zostanie zwolniona.

Zastanów się przed potwierdzeniem: oferta jest wiążąca i nie można jej wycofać.
$pl$),
    ('faq-bazaar-cancel', 'Can I cancel my character auction?', $en$
If the auction can still be cancelled, you will see the cancel option on its page. The character returns to you after the game confirms that it can be released safely, which can take a moment. A listing deposit may be kept.
$en$, 'Czy mogę anulować aukcję swojej postaci?', $pl$
Jeśli aukcję można jeszcze anulować, zobaczysz tę opcję na jej stronie. Postać wróci do Ciebie, gdy gra potwierdzi, że można ją bezpiecznie zwolnić, co może chwilę potrwać. Kaucja za wystawienie może zostać zatrzymana.
$pl$),
    ('faq-bazaar-coins-wait', 'I sold my character. When do I get the coins?', $en$
You receive the coins when the auction has been paid and the game has moved the character to the buyer. Until then your auction page shows which step is in progress.

Some of the coins may not be transferable at once if the buyer paid with recently bought coins. The date is shown next to your balance in the [shop](/en/shop). If the status has not changed for a day, send us [a support ticket](/en/support/tickets/create).
$en$, 'Moja postać została sprzedana. Kiedy dostanę coiny?', $pl$
Coiny otrzymasz, gdy aukcja zostanie opłacona, a gra przeniesie postać do kupującego. Do tego czasu strona aukcji pokazuje, który etap trwa.

Części coinów możesz nie móc od razu przekazać dalej, jeśli kupujący zapłacił niedawno kupionymi coinami. Datę znajdziesz obok salda w [sklepie](/pl/shop). Jeśli stan nie zmienił się od doby, wyślij nam [zgłoszenie](/pl/support/tickets/create).
$pl$),
    ('faq-bazaar-direct', 'Can I move a character straight to another account?', $en$
No. The only way to change the owner of a character is a sale in the Character bazaar. Sharing or trading whole accounts is not safe: the previous owner may recover the account, and we cannot help you get it back.
$en$, 'Czy mogę przenieść postać bezpośrednio na inne konto?', $pl$
Nie. Właściciela postaci można zmienić tylko przez sprzedaż na Bazarze postaci. Udostępnianie i handel całymi kontami nie są bezpieczne: poprzedni właściciel może odzyskać konto, a my nie będziemy mogli go zwrócić.
$pl$),
    ('faq-coins-what', 'What are coins and what can I buy with them?', $en$
Coins are the currency of the Oteryn shop. With coins you can buy Premium time and other offers shown in the [shop](/en/shop), pay for character services and bid in auctions that are priced in coins.

Your balance belongs to the account, not to one character. You can check it and every change in the [shop history](/en/shop/history).
$en$, 'Czym są coiny i co można za nie kupić?', $pl$
Coiny to waluta sklepu Oteryn. Możesz za nie kupić czas Premium i inne oferty widoczne w [sklepie](/pl/shop), opłacić usługi postaci oraz licytować na aukcjach z ceną w coinach.

Saldo należy do konta, a nie do jednej postaci. Sprawdzisz je razem ze wszystkimi zmianami w [historii sklepu](/pl/shop/history).
$pl$),
    ('faq-coins-buy', 'How do I buy coins?', $en$
Sign in, open [Buy coins](/en/shop/coins) and choose a package. You see the full price before you pay. When the payment is confirmed, the coins appear on your account.

If the page says that it works in test mode, no real money is charged.
$en$, 'Jak kupić coiny?', $pl$
Zaloguj się, otwórz [Doładuj coiny](/pl/shop/coins) i wybierz paczkę. Pełną cenę widzisz przed zapłatą. Po potwierdzeniu płatności coiny pojawią się na koncie.

Jeśli strona informuje o trybie testowym, nie pobieramy prawdziwych pieniędzy.
$pl$),
    ('faq-coins-missing', 'I paid but have no coins. What now?', $en$
Open your [payments](/en/panel/payments) and check the status. Some payment methods need more time to confirm. Do not pay a second time while the first payment is pending.

If the payment was refused, contact your bank or payment provider, or choose another method. If it is marked as paid but the coins are missing, send us [a support ticket](/en/support/tickets/create) with the date and the payment number. Do not send card details.
$en$, 'Płatność wykonana, ale nie mam coinów. Co teraz?', $pl$
Otwórz swoje [płatności](/pl/panel/payments) i sprawdź stan. Niektóre metody potrzebują więcej czasu na potwierdzenie. Nie płać drugi raz, dopóki pierwsza płatność jest w toku.

Jeśli płatność została odrzucona, skontaktuj się z bankiem lub operatorem płatności albo wybierz inną metodę. Jeśli jest oznaczona jako opłacona, a coinów brakuje, wyślij nam [zgłoszenie](/pl/support/tickets/create) z datą i numerem płatności. Nie podawaj danych karty.
$pl$),
    ('faq-coins-transferable', 'Why can''t I send or trade some of my coins?', $en$
Newly bought coins can have a waiting period before they may leave your account, usually 30 days and longer for some payment methods. It limits the damage caused by stolen cards. You can still use these coins for purchases that stay on your own account, such as Premium time.

The [shop](/en/shop) shows how many coins are transferable now and when the next ones will be. Outgoing coins can also be held for a time after an account recovery.
$en$, 'Dlaczego nie mogę przekazać części coinów?', $pl$
Świeżo kupione coiny mogą mieć okres oczekiwania, zanim będzie można je przekazać z konta. Zwykle to 30 dni, a przy niektórych metodach płatności dłużej. Ogranicza to szkody po kradzieży karty. Nadal możesz ich użyć do zakupów, które zostają na Twoim koncie, na przykład czasu Premium.

[Sklep](/pl/shop) pokazuje, ile coinów możesz przekazać teraz i kiedy dojdą kolejne. Przekazywanie coinów może też zostać wstrzymane na pewien czas po odzyskaniu konta.
$pl$),
    ('faq-coins-transfer', 'How do I send coins to another player?', $en$
Ask the other player for their transfer ID. They find it on the [Transfer coins](/en/shop/transfer) page. Open the same page, enter the ID and the number of coins, and check both before you confirm.

A transfer cannot be undone. If the coins go to the wrong account, only its owner can send them back.
$en$, 'Jak przekazać coiny innemu graczowi?', $pl$
Poproś drugą osobę o jej identyfikator do przelewów. Znajdzie go na stronie [Przekaż coiny](/pl/shop/transfer). Otwórz tę samą stronę, wpisz identyfikator i liczbę coinów, a przed potwierdzeniem sprawdź jedno i drugie.

Przekazania nie można cofnąć. Jeśli coiny trafią na niewłaściwe konto, odesłać je może tylko jego właściciel.
$pl$),
    ('faq-coins-code', 'How do I use a gift code?', $en$
Sign in, open the [code page](/en/shop/codes) and enter the code. Your [redemption history](/en/shop/history/redemptions) shows what you received.

If a code is refused, check for typing mistakes. It may also have expired or been used already. Only use codes from official Oteryn sources.
$en$, 'Jak użyć kodu podarunkowego?', $pl$
Zaloguj się, otwórz [stronę kodów](/pl/shop/codes) i wpisz kod. W [historii kodów](/pl/shop/history/redemptions) zobaczysz, co udało się odebrać.

Jeśli kod został odrzucony, sprawdź, czy nie ma w nim literówki. Mógł też wygasnąć lub zostać już użyty. Korzystaj tylko z kodów z oficjalnych źródeł Oteryn.
$pl$),
    ('faq-premium-buy', 'How do I buy Premium time?', $en$
Buy coins first, then choose a Premium offer in the [shop](/en/shop). Longer periods cost less per day. New days are added to the time you already have.

Your [Premium page](/en/panel/premium) shows the end date and the history. Premium belongs to the account, so it covers all of its characters.
$en$, 'Jak kupić czas Premium?', $pl$
Najpierw kup coiny, a potem wybierz ofertę Premium w [sklepie](/pl/shop). Przy dłuższych okresach dzień kosztuje mniej. Nowe dni dodajemy do czasu, który już masz.

Na stronie [Premium](/pl/panel/premium) sprawdzisz datę końca i historię. Premium należy do konta, więc obejmuje wszystkie jego postacie.
$pl$),
    ('faq-premium-refund', 'Can I return a purchase or move Premium to another account?', $en$
Premium time cannot be moved to another account or changed back into coins. Check the account and the offer before you confirm.

If the game could not deliver a purchase, the order is cancelled and the coins return to your balance. You can follow it in your [store orders](/en/account/store-orders). For anything else, including your rights as a consumer, see the [Terms of Service](/en/legal/terms) or write to us in [a support ticket](/en/support/tickets/create).
$en$, 'Czy mogę zwrócić zakup lub przenieść Premium na inne konto?', $pl$
Czasu Premium nie można przenieść na inne konto ani zamienić z powrotem na coiny. Przed potwierdzeniem sprawdź konto i ofertę.

Jeśli gra nie mogła dostarczyć zakupu, zamówienie zostaje anulowane, a coiny wracają na saldo. Sprawdzisz to w [zamówieniach ze sklepu](/pl/account/store-orders). W innych sprawach, także dotyczących praw konsumenta, zajrzyj do [Regulaminu](/pl/legal/terms) lub napisz do nas w [zgłoszeniu](/pl/support/tickets/create).
$pl$),
    ('faq-game-worlds', 'How do I choose a game world?', $en$
The [world list](/en/worlds) shows the type of each world, its status and how many players are online. Worlds differ mainly in the rules for fights between players, so check the type first. If you want to play with friends, choose the same world.

A character lives on one world. Moving it later is possible only when world transfers are available.
$en$, 'Jak wybrać świat gry?', $pl$
[Lista światów](/pl/worlds) pokazuje typ każdego świata, jego stan i liczbę graczy online. Światy różnią się głównie zasadami walki między graczami, więc najpierw sprawdź typ. Jeśli chcesz grać ze znajomymi, wybierzcie ten sam świat.

Postać należy do jednego świata. Późniejsze przeniesienie jest możliwe tylko wtedy, gdy dostępne są transfery między światami.
$pl$),
    ('faq-game-no-data', 'Why does the website show no data or old data about the game?', $en$
Characters, online players, houses, guilds and statistics come directly from the game server. If the server is down or has not sent new data yet, we say that the data is unavailable instead of guessing. Changes in the game can also take a few minutes to appear.

Check the [world list](/en/worlds) first. If only one page is wrong while the world is online, please [report it](/en/support/report-a-bug).
$en$, 'Dlaczego strona nie pokazuje danych z gry albo są nieaktualne?', $pl$
Postacie, gracze online, domy, gildie i statystyki pochodzą prosto z serwera gry. Jeśli serwer nie działa lub nie przysłał jeszcze nowych danych, piszemy, że danych brak, zamiast zgadywać. Zmiany z gry mogą też pojawić się po kilku minutach.

Najpierw sprawdź [listę światów](/pl/worlds). Jeśli świat działa, a tylko jedna strona pokazuje błędne dane, [zgłoś to](/pl/support/report-a-bug).
$pl$),
    ('faq-game-death-missing', 'Why is a death or a character missing from the website?', $en$
The owner may have hidden this information in the character's profile settings. New deaths can also appear with a delay, and older ones drop off the [list of recent deaths](/en/deaths).
$en$, 'Dlaczego na stronie nie widać śmierci lub postaci?', $pl$
Właściciel mógł ukryć te informacje w ustawieniach profilu postaci. Nowe śmierci mogą też pojawić się z opóźnieniem, a starsze znikają z [listy ostatnich śmierci](/pl/deaths).
$pl$),
    ('faq-game-test-server', 'What is the test server?', $en$
A test server lets players try the game and the website before they are finished. A notice at the top of every page tells you when you are on one.

Payments there are not real, things may change or break, and accounts and characters can be deleted at any time. Use a password that you do not use elsewhere, and please [report the errors](/en/support/report-a-bug) that you find.
$en$, 'Czym jest serwer testowy?', $pl$
Serwer testowy pozwala wypróbować grę i stronę, zanim będą gotowe. Gdy z niego korzystasz, na górze każdej strony widać informację.

Płatności nie są tam prawdziwe, wiele rzeczy może się zmieniać lub nie działać, a konta i postacie mogą zostać usunięte w każdej chwili. Użyj hasła, którego nie masz nigdzie indziej, i [zgłaszaj znalezione błędy](/pl/support/report-a-bug).
$pl$),
    ('faq-client-login', 'I cannot log in to the game. What should I check?', $en$
1. Try to [sign in on this website](/en/login) with the same details. If that fails, use [Forgot password](/en/forgot-password).
2. Make sure that you have confirmed your email address and have at least one character.
3. Check in the [world list](/en/worlds) that the world is online, and look for maintenance in the [News](/en/news).
4. Download the current client from the [download page](/en/download). An old version may be refused.
5. After several failed attempts, wait a few minutes before you try again.

If this does not help, send us [a support ticket](/en/support/tickets/create) with the time and the exact error message.
$en$, 'Nie mogę zalogować się do gry. Co sprawdzić?', $pl$
1. Spróbuj [zalogować się na stronie](/pl/login) tymi samymi danymi. Jeśli się nie uda, użyj opcji [Nie pamiętam hasła](/pl/forgot-password).
2. Upewnij się, że Twój adres e-mail jest potwierdzony i że masz co najmniej jedną postać.
3. Sprawdź na [liście światów](/pl/worlds), czy świat działa, a w [Aktualnościach](/pl/news), czy nie trwa przerwa techniczna.
4. Pobierz aktualnego klienta ze [strony pobierania](/pl/download). Stara wersja może zostać odrzucona.
5. Po kilku nieudanych próbach odczekaj parę minut.

Jeśli to nie pomoże, wyślij nam [zgłoszenie](/pl/support/tickets/create) z godziną i dokładnym komunikatem błędu.
$pl$),
    ('faq-client-lag', 'The game lags or disconnects me. What can I do?', $en$
Close programs that use your connection, use a cable instead of Wi-Fi if you can, and restart your router. Check whether other websites and games are slow as well. If they are, contact your internet provider.

Then look at the [world list](/en/worlds) and the [News](/en/news) to see whether there is a known problem. If it keeps happening, tell us in [a support ticket](/en/support/tickets/create) on which world and at what time.
$en$, 'Gra się zacina albo mnie rozłącza. Co mogę zrobić?', $pl$
Zamknij programy, które obciążają łącze, w miarę możliwości użyj kabla zamiast Wi-Fi i uruchom ponownie router. Sprawdź, czy inne strony i gry też działają wolno. Jeśli tak, skontaktuj się z dostawcą internetu.

Następnie zajrzyj na [listę światów](/pl/worlds) i do [Aktualności](/pl/news), aby sprawdzić, czy problem jest znany. Jeśli się powtarza, napisz nam w [zgłoszeniu](/pl/support/tickets/create), na którym świecie i o której godzinie.
$pl$),
    ('faq-client-crash', 'The client is slow, crashes or does not start. What can I do?', $en$
Update your graphics driver and your operating system, and restart the computer. Then install the newest client from the [download page](/en/download) again and choose the version for your system and processor. Check whether your antivirus blocked the client.

If it still fails, follow the [bug reporting guide](/en/support/report-a-bug). Tell us your operating system, graphics card, client version and what you did just before the problem.
$en$, 'Klient działa wolno, wyłącza się lub nie uruchamia. Co mogę zrobić?', $pl$
Zaktualizuj sterownik karty graficznej i system, a potem uruchom komputer ponownie. Następnie zainstaluj jeszcze raz najnowszego klienta ze [strony pobierania](/pl/download), wybierając wersję dla swojego systemu i procesora. Sprawdź, czy program antywirusowy nie zablokował klienta.

Jeśli to nie pomoże, skorzystaj z [instrukcji zgłaszania błędów](/pl/support/report-a-bug). Podaj system, kartę graficzną, wersję klienta i co działo się tuż przed problemem.
$pl$),
    ('faq-rules-report-player', 'How do I report a player, a name or a post?', $en$
Open [Reports](/en/support/reports) and create a report. Choose whether it is about a player, content or a guild, pick the category and describe what happened. Give the time, the world and exact quotes if you can.

You can follow your reports from the last 30 days on the same page. To protect privacy we do not always tell you what action was taken. Repeated unjustified reports can block reporting for a time.
$en$, 'Jak zgłosić gracza, imię lub wpis?', $pl$
Otwórz [Zgłoszenia naruszeń](/pl/support/reports) i utwórz nowe. Wybierz, czy dotyczy gracza, treści czy gildii, wskaż kategorię i opisz zdarzenie. Jeśli możesz, podaj czas, świat i dokładne cytaty.

Swoje zgłoszenia z ostatnich 30 dni znajdziesz na tej samej stronie. Ze względu na prywatność nie zawsze podajemy, jakie działanie podjęto. Powtarzające się bezzasadne zgłoszenia mogą na pewien czas zablokować możliwość zgłaszania.
$pl$),
    ('faq-rules-bots', 'Are bots and other helper programs allowed?', $en$
No. Programs that play for you, automate actions or change the client are forbidden, and so is using game errors for an advantage. This is part of the [community rules](/en/rules).

If you think someone uses a bot, [report the player](/en/support/reports) with the world, the time and the place. If you find an error in the game, [report the bug](/en/support/report-a-bug) and do not use it.
$en$, 'Czy boty i inne programy wspomagające są dozwolone?', $pl$
Nie. Programy, które grają za Ciebie, automatyzują działania lub zmieniają klienta, są zabronione. Tak samo wykorzystywanie błędów gry dla uzyskania przewagi. Mówią o tym [zasady społeczności](/pl/rules).

Jeśli podejrzewasz, że ktoś używa bota, [zgłoś gracza](/pl/support/reports), podając świat, czas i miejsce. Jeśli znajdziesz błąd w grze, [zgłoś go](/pl/support/report-a-bug) i nie wykorzystuj.
$pl$),
    ('faq-rules-punishment', 'What happens if I break the rules, and can I appeal?', $en$
Depending on what happened, you can receive a warning, a chat mute, a restriction or a suspension of the account. Your [sanction history](/en/account/sanctions) shows the reason and the end date.

If you think that a decision is wrong, open it in the sanction history and send an appeal. Explain calmly what we should check. The answer appears in the same place.
$en$, 'Co grozi za złamanie zasad i czy mogę się odwołać?', $pl$
Zależnie od zdarzenia możesz otrzymać ostrzeżenie, wyciszenie na czacie, ograniczenie lub zawieszenie konta. W [historii sankcji](/pl/account/sanctions) znajdziesz powód i datę końca.

Jeśli uważasz, że decyzja jest błędna, otwórz ją w historii sankcji i wyślij odwołanie. Spokojnie wyjaśnij, co powinniśmy sprawdzić. Odpowiedź pojawi się w tym samym miejscu.
$pl$),
    ('faq-ticket-create', 'How do I contact support?', $en$
Sign in and [create a support ticket](/en/support/tickets/create). Choose the category that fits and describe one problem per ticket: what happened, when, on which world and what you expected. You can attach screenshots after sending it.

You can have up to 10 open tickets. Do not open another one for the same problem, but reply in the existing one. Never send passwords, codes or card details.
$en$, 'Jak skontaktować się z pomocą?', $pl$
Zaloguj się i [utwórz zgłoszenie do pomocy](/pl/support/tickets/create). Wybierz pasującą kategorię i opisz jeden problem w jednym zgłoszeniu: co się stało, kiedy, na którym świecie i czego się spodziewasz. Po wysłaniu możesz dołączyć zrzuty ekranu.

Możesz mieć do 10 otwartych zgłoszeń. W tej samej sprawie nie otwieraj kolejnego, tylko odpowiedz w istniejącym. Nigdy nie wysyłaj haseł, kodów ani danych karty.
$pl$),
    ('faq-ticket-ideas', 'Where can I suggest an idea for Oteryn?', $en$
Share it on the [community forum](/en/forum), where other players can comment on it. Search first, because someone may have had the same idea. To write on the forum you need a confirmed email address and an account that is at least 24 hours old.

We read the suggestions but cannot promise to answer each one or to carry it out.
$en$, 'Gdzie mogę zaproponować pomysł dla Oteryn?', $pl$
Opisz go na [forum społeczności](/pl/forum), gdzie skomentują go inni gracze. Najpierw poszukaj, bo ktoś mógł mieć podobny pomysł. Aby pisać na forum, potrzebujesz potwierdzonego adresu e-mail i konta istniejącego od co najmniej 24 godzin.

Czytamy propozycje, ale nie możemy obiecać odpowiedzi na każdą ani jej realizacji.
$pl$)
),
new_pages AS (
    INSERT INTO pages (id, slug)
    SELECT uuidv7(), slug FROM editions
    ON CONFLICT (slug) DO NOTHING
    RETURNING id, slug
),
english AS (
    INSERT INTO editorial_pages (page_id, locale, title, body, published_at)
    SELECT p.id, 'en', e.en_title, trim(e.en_body, E'\n'), now()
    FROM new_pages p JOIN editions e USING (slug)
    RETURNING page_id, locale, revision, updated_at, to_jsonb(editorial_pages) AS snapshot
),
polish AS (
    INSERT INTO editorial_pages (page_id, locale, title, body, published_at, source_revision)
    SELECT p.id, 'pl', e.pl_title, trim(e.pl_body, E'\n'), now(), en.revision
    FROM new_pages p JOIN editions e USING (slug) JOIN english en ON en.page_id = p.id
    RETURNING page_id, locale, updated_at, to_jsonb(editorial_pages) AS snapshot
)
INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, baseline, snapshot)
SELECT 'page', p.slug, s.locale, s.updated_at, true, s.snapshot
FROM new_pages p
JOIN (SELECT page_id, locale, updated_at, snapshot FROM english
      UNION ALL
      SELECT page_id, locale, updated_at, snapshot FROM polish) s ON s.page_id = p.id;
