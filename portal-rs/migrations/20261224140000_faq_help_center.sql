-- Answers to common player questions, published only for slugs without a page.
-- The first history entry is stored with each edition, so it can be restored.
WITH editions(slug, en_title, en_body, pl_title, pl_body) AS (
    VALUES
    ('faq-password-email', 'I forgot my password but can open my mailbox', $en$
Open [Forgot password](/en/forgot-password) and enter the email address of your account. We send you a link that works for 60 minutes. Open it and set a new password of at least 10 characters.

If the message does not arrive, check the spam folder and make sure that you entered the address you registered with. If you use two-factor authentication, you will still need a code when you sign in.
$en$, 'Nie pamiętam hasła, ale mam dostęp do skrzynki e-mail', $pl$
Otwórz stronę [Nie pamiętam hasła](/pl/forgot-password) i podaj adres e-mail konta. Wyślemy Ci link, który działa przez 60 minut. Otwórz go i ustaw nowe hasło mające co najmniej 10 znaków.

Jeśli wiadomość nie dociera, sprawdź folder ze spamem i upewnij się, że podajesz adres użyty przy rejestracji. Jeśli korzystasz z uwierzytelniania dwuskładnikowego, przy logowaniu nadal będzie potrzebny kod.
$pl$),
    ('faq-password-backup-email', 'I forgot my password and can open only my backup mailbox', $en$
If you added and confirmed a backup email address earlier, open [Forgot password](/en/forgot-password) and enter the backup address instead of the main one. The link to set a new password goes there.

After signing in, set a new main address in [Email security](/en/account/security/email). A backup address that was never confirmed cannot be used.
$en$, 'Nie pamiętam hasła i mam dostęp tylko do zapasowej skrzynki', $pl$
Jeśli wcześniej dodano i potwierdzono zapasowy adres e-mail, otwórz stronę [Nie pamiętam hasła](/pl/forgot-password) i podaj adres zapasowy zamiast głównego. Link do ustawienia nowego hasła trafi właśnie tam.

Po zalogowaniu ustaw nowy adres główny w [Bezpieczeństwie adresu e-mail](/pl/account/security/email). Niepotwierdzonego adresu zapasowego nie można użyć.
$pl$),
    ('faq-password-recovery-key', 'I forgot my password and have no mailbox, but I have a recovery key', $en$
Open [Account recovery with a key](/en/recovery-key). Enter the email address of the account, the recovery key and a new password. You do not need access to the mailbox.

The key works only once. After signing in, set an email address that you can open and create a [new recovery key](/en/account/recovery-key).
$en$, 'Nie pamiętam hasła i nie mam skrzynki, ale mam klucz odzyskiwania', $pl$
Otwórz [Odzyskiwanie konta kluczem](/pl/recovery-key). Podaj adres e-mail konta, klucz odzyskiwania i nowe hasło. Dostęp do skrzynki nie jest potrzebny.

Klucz działa tylko raz. Po zalogowaniu ustaw adres e-mail, do którego masz dostęp, i utwórz [nowy klucz odzyskiwania](/pl/account/recovery-key).
$pl$),
    ('faq-password-nothing', 'I have no password, no mailbox and no recovery key', $en$
Look for a device or browser on which you are still signed in. From there you can write to us in [a support ticket](/en/support/tickets/create). Try to get your mailbox back from its provider as well, because that is often the quickest way.

If none of this is possible, we usually cannot return the account. We have no safe way to check who the owner is, and handing it over on a claim alone would put every player at risk.
$en$, 'Nie mam hasła, skrzynki ani klucza odzyskiwania', $pl$
Poszukaj urządzenia lub przeglądarki, w której konto jest nadal zalogowane. Możesz stamtąd napisać do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create). Spróbuj też odzyskać skrzynkę u jej dostawcy, bo często jest to najszybsza droga.

Jeśli nic z tego nie jest możliwe, zwykle nie możemy oddać konta. Nie mamy bezpiecznego sposobu, aby sprawdzić, kto jest właścicielem, a wydanie konta na słowo narażałoby wszystkich graczy.
$pl$),
    ('faq-account-email-hacked', 'Someone else got into my mailbox. What should I do?', $en$
1. Get the mailbox back through its provider, change its password and sign out other devices there.
2. Then [change your Oteryn password](/en/account/security), because a password reset may have been requested through that mailbox.
3. Check in [Email security](/en/account/security/email) that both addresses are yours.
4. Sign out unknown devices in [Account sessions](/en/account/sessions) and turn on [two-factor authentication](/en/mfa).

If you cannot get the mailbox back, move the account to another address as soon as possible.
$en$, 'Ktoś przejął moją skrzynkę e-mail. Co zrobić?', $pl$
1. Odzyskaj skrzynkę u jej dostawcy, zmień do niej hasło i wyloguj tam inne urządzenia.
2. Następnie [zmień hasło do Oteryn](/pl/account/security), bo przez tę skrzynkę można było poprosić o nowe.
3. Sprawdź w [Bezpieczeństwie adresu e-mail](/pl/account/security/email), czy oba adresy należą do Ciebie.
4. Wyloguj nieznane urządzenia w [Sesjach konta](/pl/account/sessions) i włącz [uwierzytelnianie dwuskładnikowe](/pl/mfa).

Jeśli nie możesz odzyskać skrzynki, jak najszybciej przenieś konto na inny adres.
$pl$),
    ('faq-account-hacker-info', 'Can you tell me who got into my account?', $en$
No. We do not give out information about other people, including names, addresses or connection details. In [Account sessions](/en/account/sessions) you can see and sign out the devices that use your account.

If you want to report a crime, contact the police. We answer official requests from the authorities.
$en$, 'Czy powiecie mi, kto wszedł na moje konto?', $pl$
Nie. Nie przekazujemy informacji o innych osobach, w tym nazwisk, adresów ani danych połączenia. W [Sesjach konta](/pl/account/sessions) zobaczysz i wylogujesz urządzenia, które korzystają z Twojego konta.

Jeśli chcesz zgłosić przestępstwo, zwróć się do policji. Odpowiadamy na oficjalne zapytania uprawnionych służb.
$pl$),
    ('faq-account-email-forgotten', 'I do not remember which email address I used', $en$
Oteryn accounts have no separate account name: you sign in with your email address. Search all your mailboxes for messages from Oteryn, for example the one that confirmed your address.

If you are still signed in on some device, you will find the address in [Email security](/en/account/security/email). We do not tell anyone which address belongs to a character, because it could help someone take the account over.
$en$, 'Nie pamiętam, jakiego adresu e-mail użyto do konta', $pl$
Konta w Oteryn nie mają osobnej nazwy: logujesz się adresem e-mail. Przeszukaj wszystkie swoje skrzynki pod kątem wiadomości od Oteryn, na przykład tej z potwierdzeniem adresu.

Jeśli na jakimś urządzeniu konto jest nadal zalogowane, adres znajdziesz w [Bezpieczeństwie adresu e-mail](/pl/account/security/email). Nikomu nie podajemy adresu przypisanego do postaci, bo mogłoby to pomóc w przejęciu konta.
$pl$),
    ('faq-account-recovery-key-new', 'I lost my recovery key and need a new one', $en$
If you can sign in, open [Recovery key](/en/account/recovery-key) and create a new one. The old key stops working when the new one is active. Write the new key down, because it is shown only once.

If you cannot sign in, ask for a new password with your main or backup email address first. A recovery key costs nothing.
$en$, 'Klucz odzyskiwania zaginął i potrzebuję nowego', $pl$
Jeśli możesz się zalogować, otwórz [Klucz odzyskiwania](/pl/account/recovery-key) i utwórz nowy. Stary klucz przestanie działać, gdy nowy będzie aktywny. Zapisz nowy klucz, bo zobaczysz go tylko raz.

Jeśli nie możesz się zalogować, najpierw poproś o nowe hasło, podając główny lub zapasowy adres e-mail. Klucz odzyskiwania nic nie kosztuje.
$pl$),
    ('faq-account-recovery-codes', 'What is the difference between a recovery key and recovery codes?', $en$
- **Recovery codes** replace the code from your authenticator app when you do not have your phone. You get several and each works once. You still need your password.
- **The recovery key** lets you set a new password when you cannot open your mailbox. You have one and it works once.

You receive the codes when you turn on [two-factor authentication](/en/mfa), and you create the key on the [Recovery key](/en/account/recovery-key) page. Keep both on paper or in a password manager.
$en$, 'Czym różni się klucz odzyskiwania od kodów odzyskiwania?', $pl$
- **Kody odzyskiwania** zastępują kod z aplikacji uwierzytelniającej, gdy nie masz telefonu. Dostajesz ich kilka i każdy działa raz. Hasło jest nadal potrzebne.
- **Klucz odzyskiwania** pozwala ustawić nowe hasło, gdy nie masz dostępu do skrzynki. Jest jeden i działa raz.

Kody dostajesz przy włączaniu [uwierzytelniania dwuskładnikowego](/pl/mfa), a klucz tworzysz na stronie [Klucz odzyskiwania](/pl/account/recovery-key). Oba trzymaj na papierze lub w menedżerze haseł.
$pl$),
    ('faq-account-message-missing', 'A message, letter or text from Oteryn has not arrived', $en$
We send only email. We do not send paper letters or text messages, so treat any text message with an Oteryn code as a fraud attempt.

If an email is missing, wait a few minutes and check the spam folder. Make sure that the address has no typing mistake and that the mailbox is not full, then ask for the message again. Only the newest link works.
$en$, 'Wiadomość, list lub SMS od Oteryn nie dociera', $pl$
Wysyłamy tylko wiadomości e-mail. Nie wysyłamy listów ani SMS-ów, więc każdy SMS z kodem Oteryn traktuj jak próbę oszustwa.

Jeśli brakuje wiadomości e-mail, poczekaj kilka minut i sprawdź folder ze spamem. Upewnij się, że adres nie zawiera literówki, a skrzynka nie jest pełna, i poproś o wiadomość ponownie. Działa tylko najnowszy link.
$pl$),
    ('faq-account-authenticator-and-key-lost', 'I lost both my authenticator and my recovery codes or key', $en$
Check whether a device is still signed in, for example a browser that you marked as trusted, or whether you added a [passkey](/en/account/passkeys). From a device that is signed in, write to us in [a support ticket](/en/support/tickets/create).

Without the authenticator, the codes, the key or a device that is signed in we may be unable to turn off the protection. It is there to stop people who know your password, so we cannot remove it just because someone asks.
$en$, 'Nie mam ani aplikacji uwierzytelniającej, ani kodów lub klucza', $pl$
Sprawdź, czy jakieś urządzenie jest nadal zalogowane, na przykład przeglądarka oznaczona jako zaufana, lub czy na koncie jest [klucz dostępu](/pl/account/passkeys). Z zalogowanego urządzenia napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create).

Bez aplikacji, kodów, klucza i zalogowanego urządzenia możemy nie być w stanie wyłączyć zabezpieczenia. Chroni ono przed osobami, które znają Twoje hasło, więc nie możemy go usunąć na samą prośbę.
$pl$),
    ('faq-account-authenticator-refused', 'My authenticator code is not accepted', $en$
The code depends on the time. Turn on automatic date and time on your phone, wait for the next code and enter it at once. Make sure that you use the entry for the right Oteryn account.

If you scanned a new code while setting the app up again, the old entry no longer works. If nothing helps, sign in with one of your recovery codes and connect the app again in [Two-factor authentication](/en/mfa).
$en$, 'Kod z aplikacji uwierzytelniającej nie działa', $pl$
Kod zależy od czasu. Włącz w telefonie automatyczną datę i godzinę, poczekaj na następny kod i od razu go wpisz. Upewnij się, że korzystasz z wpisu dla właściwego konta Oteryn.

Jeśli przy ponownej konfiguracji zeskanowano nowy kod, stary wpis już nie działa. Gdy nic nie pomaga, zaloguj się jednym z kodów odzyskiwania i połącz aplikację ponownie na stronie [Uwierzytelnianie dwuskładnikowe](/pl/mfa).
$pl$),
    ('faq-account-authenticator-email', 'Can I get my login code by email?', $en$
If your account uses an authenticator app, the code comes from the app and not from an email. The app works without the internet and creates a new code every 30 seconds.

If you expected a message about a changed setting or a new password and it is not there, check the spam folder and the address in [Email security](/en/account/security/email).
$en$, 'Czy mogę dostać kod do logowania e-mailem?', $pl$
Jeśli konto korzysta z aplikacji uwierzytelniającej, kod pochodzi z aplikacji, a nie z wiadomości e-mail. Aplikacja działa bez internetu i co 30 sekund tworzy nowy kod.

Jeśli czekasz na wiadomość o zmianie ustawień lub nowym haśle i jej nie ma, sprawdź folder ze spamem oraz adres w [Bezpieczeństwie adresu e-mail](/pl/account/security/email).
$pl$),
    ('faq-account-frozen', 'My account is blocked. What can I do?', $en$
Open your [sanction history](/en/account/sanctions). It shows the reason, the end date and whether you can appeal. If the block is a mistake, send the appeal there.

Purchases can also be stopped because a payment was charged back or your email address was changed recently. In that case you can still sign in, and [your payments](/en/panel/payments) show the payment concerned. If you find no reason in either place, write to us in [a support ticket](/en/support/tickets/create).
$en$, 'Moje konto jest zablokowane. Co mogę zrobić?', $pl$
Otwórz [historię sankcji](/pl/account/sanctions). Zobaczysz tam powód, datę zakończenia i to, czy można się odwołać. Jeśli blokada jest pomyłką, wyślij stamtąd odwołanie.

Zakupy mogą też być wstrzymane z powodu cofniętej płatności lub niedawnej zmiany adresu e-mail. Wtedy nadal możesz się zalogować, a w [płatnościach](/pl/panel/payments) zobaczysz, o którą wpłatę chodzi. Jeśli w żadnym z tych miejsc nie ma powodu, napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create).
$pl$),
    ('faq-bazaar-requirements', 'What do I need to sell a character?', $en$
You need a confirmed email address, [two-factor authentication](/en/mfa) and your password. The character must be logged out and must not wait for a name change, a transfer or deletion. A character that you bought can be sold again after 30 days.

An account with a sanction or an unpaid coin debt may be unable to trade. The page for [selling a character](/en/account/bazaar/sell) shows only characters whose ownership the game has confirmed.
$en$, 'Czego potrzebuję, aby sprzedać postać?', $pl$
Potrzebujesz potwierdzonego adresu e-mail, [uwierzytelniania dwuskładnikowego](/pl/mfa) i hasła. Postać musi być wylogowana i nie może czekać na zmianę imienia, transfer ani usunięcie. Kupioną postać można sprzedać ponownie po 30 dniach.

Konto z sankcją lub długiem w coinach może nie mieć dostępu do handlu. Strona [sprzedaży postaci](/pl/account/bazaar/sell) pokazuje tylko postacie, których właściciela potwierdziła gra.
$pl$),
    ('faq-bazaar-what-included', 'What do I receive together with a bought character?', $en$
You receive the character as the auction shows it: its level and skills, the items it carries and owns, outfits, mounts, achievements and quest progress. Read the whole offer before you bid, because it is the list that counts.

Premium time and coins belong to the account, not to the character, so they stay with the seller.
$en$, 'Co dostaję razem z kupioną postacią?', $pl$
Dostajesz postać w stanie pokazanym na aukcji: jej poziom i umiejętności, przedmioty, stroje, wierzchowce, osiągnięcia i postęp w zadaniach. Przed licytacją przeczytaj całą ofertę, bo to ona jest wiążąca.

Czas Premium i coiny należą do konta, a nie do postaci, więc zostają u sprzedającego.
$pl$),
    ('faq-bazaar-cancel-bid', 'Can I withdraw my bid?', $en$
No. A bid is binding and stays valid until someone outbids you or the auction ends. The highest amount you entered stays reserved for that time.

If you are outbid, the reserved amount is released. As the leader you can raise your limit, but you cannot lower it.
$en$, 'Czy mogę wycofać swoją ofertę?', $pl$
Nie. Oferta jest wiążąca i obowiązuje, dopóki ktoś jej nie przebije lub aukcja się nie skończy. Najwyższa podana kwota pozostaje w tym czasie zarezerwowana.

Gdy ktoś Cię przebije, zarezerwowana kwota zostanie zwolniona. Prowadząc w licytacji, możesz podnieść swój limit, ale nie możesz go obniżyć.
$pl$),
    ('faq-bazaar-cancelled', 'What happens when an auction is cancelled?', $en$
The character goes back to the seller and everything reserved for bids is released to the bidders. Nobody pays. The game must first confirm that the character can be released safely, so it may take a moment.

Our staff can also stop an auction, for example when the account may have been stolen. You will find the state of your auctions in [Bazaar activity](/en/account/bazaar/activity).
$en$, 'Co się dzieje, gdy aukcja zostanie anulowana?', $pl$
Postać wraca do sprzedającego, a kwoty zarezerwowane na oferty wracają do licytujących. Nikt nie płaci. Gra musi najpierw potwierdzić, że postać można bezpiecznie zwolnić, więc może to chwilę potrwać.

Aukcję może też zatrzymać nasza obsługa, na przykład gdy konto mogło zostać skradzione. Stan swoich aukcji znajdziesz w [Aktywności na bazarze](/pl/account/bazaar/activity).
$pl$),
    ('faq-bazaar-fee', 'Do I get the auction fee back if nobody buys my character?', $en$
Listing a character is free at the moment, so there is nothing to return. We take a commission only from a completed sale, and the auction page shows it before you confirm.

If a listing deposit is introduced, you will see its amount and the return rules before you list the character.
$en$, 'Czy dostanę zwrot opłaty, jeśli nikt nie kupi mojej postaci?', $pl$
Wystawienie postaci jest obecnie bezpłatne, więc nie ma czego zwracać. Prowizję pobieramy tylko od zakończonej sprzedaży, a jej wysokość widać na stronie aukcji przed potwierdzeniem.

Jeśli pojawi się kaucja za wystawienie, zobaczysz jej kwotę i zasady zwrotu, zanim wystawisz postać.
$pl$),
    ('faq-bazaar-coins-locked', 'Why can''t I transfer some of the coins I got for a character?', $en$
The buyer may have paid with coins that still had a waiting period. That period moves to you together with the coins. You can use them in the shop for your own account at once, but you can send them to others only after the date shown.

The [shop](/en/shop) shows how many coins are transferable now and when the next ones will be.
$en$, 'Dlaczego części coinów za postać nie mogę przekazać?', $pl$
Kupujący mógł zapłacić coinami, które miały jeszcze okres oczekiwania. Ten okres przechodzi na Ciebie razem z coinami. W sklepie na własne konto możesz ich użyć od razu, ale innym graczom wyślesz je dopiero po podanej dacie.

[Sklep](/pl/shop) pokazuje, ile coinów możesz przekazać teraz i kiedy odblokują się kolejne.
$pl$),
    ('faq-bazaar-world-transfer', 'Can a pending world transfer stop me from selling a character?', $en$
Yes. A character with a service in progress cannot be sold, because its state could change during the auction. Wait until the game confirms or refuses the service and list the character then.

World transfers are not on sale yet, so today this mostly concerns name changes and deletion.
$en$, 'Czy oczekujący transfer świata blokuje sprzedaż postaci?', $pl$
Tak. Postaci z usługą w toku nie można sprzedać, bo jej stan mógłby się zmienić podczas aukcji. Poczekaj, aż gra potwierdzi lub odrzuci usługę, i dopiero wtedy wystaw postać.

Transfery między światami nie są jeszcze sprzedawane, więc dziś dotyczy to głównie zmiany imienia i usuwania.
$pl$),
    ('faq-bazaar-main-character', 'Can I sell the main character of my account?', $en$
Yes. Oteryn does not treat any character as the main one in auctions, so each may be sold if it meets the requirements. After the sale your account keeps its Premium time, coins, history and other characters.

If you show a chosen character or its achievements on your profile, select them again after the sale.
$en$, 'Czy mogę sprzedać główną postać na koncie?', $pl$
Tak. Przy aukcjach Oteryn nie wyróżnia głównej postaci, więc każdą można sprzedać, jeśli spełnia wymagania. Po sprzedaży konto zachowuje czas Premium, coiny, historię i pozostałe postacie.

Jeśli na profilu pokazujesz wybraną postać lub jej osiągnięcia, po sprzedaży wybierz je ponownie.
$pl$),
    ('faq-character-old-name', 'Can I have the name of a deleted or renamed character?', $en$
Yes, if it is free. After a name change the old name stays reserved for 30 days. The name of a deleted character is free only after the deletion is final, because until then the owner can restore it.

We do not keep waiting lists and cannot reserve a name for you. Try it when you [create a character](/en/account/characters/new).
$en$, 'Czy mogę dostać imię usuniętej lub przemianowanej postaci?', $pl$
Tak, jeśli jest wolne. Po zmianie imienia stare pozostaje zarezerwowane przez 30 dni. Imię usuniętej postaci zwalnia się dopiero po ostatecznym usunięciu, bo do tego czasu właściciel może ją przywrócić.

Nie prowadzimy list oczekujących i nie możemy zarezerwować imienia. Wypróbuj je podczas [tworzenia postaci](/pl/account/characters/new).
$pl$),
    ('faq-character-rename', 'How do I change the name of my character?', $en$
Log the character out, open it in the account panel and choose its services. If a name change is available, enter the new name, check the price in coins and confirm with your password. The game makes the change, and until it confirms, the request is shown as pending.

The new name must follow the same rules as for a new character. After one change you have to wait before the next. The game may refuse the request, and then the coins return to your balance.
$en$, 'Jak zmienić imię postaci?', $pl$
Wyloguj postać, otwórz ją w panelu konta i wybierz usługi. Jeśli zmiana imienia jest dostępna, wpisz nowe imię, sprawdź cenę w coinach i potwierdź hasłem. Zmianę wykonuje gra, a do czasu jej potwierdzenia wniosek ma stan oczekujący.

Nowe imię musi spełniać te same zasady co imię nowej postaci. Po zmianie trzeba odczekać, zanim zrobisz następną. Gra może odrzucić wniosek i wtedy coiny wracają na saldo.
$pl$),
    ('faq-account-two-factor-off', 'How do I turn off two-factor authentication?', $en$
Open [Two-factor authentication](/en/mfa) and choose to turn it off. You need your verified email address and your [recovery key](/en/account/recovery-key). The key is used up, and all sessions are signed out.

We advise against it, because without a second factor your password alone is enough to get in. Selling characters needs it to be on. If you only have a new phone, you do not have to turn it off.
$en$, 'Jak wyłączyć uwierzytelnianie dwuskładnikowe?', $pl$
Otwórz [Uwierzytelnianie dwuskładnikowe](/pl/mfa) i wybierz wyłączenie. Potrzebujesz potwierdzonego adresu e-mail i [klucza odzyskiwania](/pl/account/recovery-key). Klucz zostanie zużyty, a wszystkie sesje wylogowane.

Odradzamy to, bo bez drugiego składnika do wejścia na konto wystarczy samo hasło. Jest też wymagane do sprzedaży postaci. Jeśli masz tylko nowy telefon, nie musisz go wyłączać.
$pl$),
    ('faq-account-two-factor-move', 'I have a new phone. How do I move my authenticator?', $en$
Many authenticator apps can copy their entries to a new phone. Do it while you still have the old one, and check that the new phone shows a working code before you erase the old one.

If your app cannot do that, sign in with a recovery code and connect the app again in [Two-factor authentication](/en/mfa).
$en$, 'Mam nowy telefon. Jak przenieść aplikację uwierzytelniającą?', $pl$
Wiele aplikacji potrafi skopiować wpisy na nowy telefon. Zrób to, póki masz stary, i zanim go wyczyścisz, sprawdź, czy nowy pokazuje działający kod.

Jeśli Twoja aplikacja tego nie umie, zaloguj się kodem odzyskiwania i połącz aplikację ponownie na stronie [Uwierzytelnianie dwuskładnikowe](/pl/mfa).
$pl$),
    ('faq-account-passkeys', 'What is a passkey?', $en$
A passkey lets you sign in with your fingerprint, face, device PIN or a security key instead of typing a password. A false website cannot steal it, because it works only on the real address.

Add one on the [Passkeys](/en/account/passkeys) page. Adding or removing a passkey signs out all browser sessions. Your password keeps working, so you will not lose access if the device breaks.
$en$, 'Czym jest klucz dostępu (passkey)?', $pl$
Klucz dostępu pozwala logować się odciskiem palca, twarzą, PIN-em urządzenia lub kluczem sprzętowym zamiast wpisywania hasła. Fałszywa strona go nie wykradnie, bo działa tylko pod prawdziwym adresem.

Dodasz go na stronie [Klucze dostępu](/pl/account/passkeys). Dodanie lub usunięcie klucza wylogowuje wszystkie sesje w przeglądarkach. Hasło nadal działa, więc awaria urządzenia nie odbierze Ci dostępu.
$pl$),
    ('faq-character-world-transfer', 'Can I move my character to another world?', $en$
**Not available yet.** World transfers are planned, but they are not on sale. When they open, you will find them among the services of your character, with the price in coins and the list of possible worlds.

For now, choose the world carefully when you create a character. The [world list](/en/worlds) shows the rules of each one.
$en$, 'Czy mogę przenieść postać na inny świat?', $pl$
**Jeszcze niedostępne.** Transfery między światami są planowane, ale nie są sprzedawane. Gdy ruszą, znajdziesz je w usługach postaci razem z ceną w coinach i listą możliwych światów.

Na razie wybierz świat uważnie już przy tworzeniu postaci. [Lista światów](/pl/worlds) pokazuje zasady każdego z nich.
$pl$),
    ('faq-world-merge', 'What happens to my character when worlds are merged?', $en$
**Not available yet.** No merger of game worlds is planned. If we ever decide on one, we will announce it in the [News](/en/news) well in advance and explain what happens to names, guilds and rankings.

You will not have to pay for a merger.
$en$, 'Co stanie się z postacią przy łączeniu światów?', $pl$
**Jeszcze niedostępne.** Nie planujemy obecnie łączenia światów. Jeśli kiedyś się na to zdecydujemy, ogłosimy to z wyprzedzeniem w [Aktualnościach](/pl/news) i wyjaśnimy, co stanie się z imionami, gildiami i rankingami.

Za połączenie światów nie trzeba będzie płacić.
$pl$),
    ('faq-world-merge-house', 'What happens to my house and items when worlds are merged?', $en$
**Not available yet.** No merger is planned, so your house is safe. Before any merger we would publish the exact rules for houses, rent and the things left inside, together with a date by which you can act.

If you leave a house for any other reason, its items go to your inbox at the depot.
$en$, 'Co stanie się z domem i przedmiotami przy łączeniu światów?', $pl$
**Jeszcze niedostępne.** Nie planujemy łączenia światów, więc Twój dom jest bezpieczny. Przed takim połączeniem podalibyśmy dokładne zasady dotyczące domów, czynszu i pozostawionych rzeczy oraz termin na działanie.

Gdy tracisz dom z innego powodu, przedmioty trafiają do Twojej skrzynki w depozycie.
$pl$),
    ('faq-world-merge-transfer', 'I bought a transfer to a world that will be merged', $en$
**Not available yet.** Neither world transfers nor mergers are open, so this cannot happen today. We will describe how the two work together before the first merger.

Follow the [News](/en/news). Paid services that the game cannot carry out are cancelled and the coins return to your balance.
$en$, 'Kupiony transfer prowadzi do świata, który będzie łączony', $pl$
**Jeszcze niedostępne.** Ani transfery, ani łączenie światów nie są uruchomione, więc dziś taka sytuacja nie wystąpi. Zasady opiszemy przed pierwszym połączeniem światów.

Śledź [Aktualności](/pl/news). Płatne usługi, których gra nie może wykonać, są anulowane, a coiny wracają na saldo.
$pl$),
    ('faq-account-registration-data', 'How do I change the personal details of my account?', $en$
An Oteryn account does not need your name or home address. Its most important detail is your email address, which you change in [Email security](/en/account/security/email).

What others see is set in [Account privacy](/en/account/privacy). You can also [download your account data](/en/account/privacy/export) there. If a payment needs billing details, you give them to the payment provider at checkout.
$en$, 'Jak zmienić dane osobowe konta?', $pl$
Konto Oteryn nie wymaga podania nazwiska ani adresu zamieszkania. Najważniejszy jest adres e-mail, który zmienisz w [Bezpieczeństwie adresu e-mail](/pl/account/security/email).

To, co widzą inni, ustawisz w [Prywatności konta](/pl/account/privacy). Możesz tam również [pobrać dane konta](/pl/account/privacy/export). Jeśli płatność wymaga danych do rozliczenia, podajesz je operatorowi płatności.
$pl$),
    ('faq-account-email-confirm', 'Why do I have to confirm my email address?', $en$
The address is how you get your account back, so we check that it is really yours. Until you confirm it, some actions stay closed, such as buying coins, selling characters and writing on the forum.

Open the link in the message we sent when you registered. If it has expired or is missing, sign in and ask for a new one.
$en$, 'Dlaczego muszę potwierdzić adres e-mail?', $pl$
Dzięki adresowi odzyskasz konto, dlatego sprawdzamy, czy naprawdę należy do Ciebie. Do czasu potwierdzenia część działań jest zablokowana, na przykład kupowanie coinów, sprzedaż postaci i pisanie na forum.

Otwórz link z wiadomości wysłanej po rejestracji. Jeśli wygasł lub go nie ma, zaloguj się i poproś o nowy.
$pl$),
    ('faq-account-delete-automatic', 'Can my account or character be deleted automatically?', $en$
We do not delete accounts because you stopped playing for a while. If this ever changes, we will write to your email address first.

There are two exceptions. On a [test server](/en/faq/game-test-server) everything can be deleted at any time. An account may also be closed for serious breaches of the [rules](/en/rules).
$en$, 'Czy konto lub postać mogą zostać usunięte automatycznie?', $pl$
Nie usuwamy kont dlatego, że ktoś przez jakiś czas nie gra. Jeśli to się zmieni, najpierw napiszemy na Twój adres e-mail.

Są dwa wyjątki. Na [serwerze testowym](/pl/faq/game-test-server) wszystko może zostać usunięte w każdej chwili. Konto możemy też zamknąć za poważne naruszenie [zasad](/pl/rules).
$pl$),
    ('faq-character-delete', 'How do I delete a character, and can I get it back?', $en$
Log the character out, open it in the account panel and choose deletion among its services. You confirm with your password. The game sets a date until which you can cancel, and the page shows the time left.

After that date the deletion is final and we cannot bring the character back. A character that is on sale cannot be deleted. Leave your guild and house first.
$en$, 'Jak usunąć postać i czy można ją odzyskać?', $pl$
Wyloguj postać, otwórz ją w panelu konta i wybierz usunięcie w usługach. Potwierdzasz je hasłem. Gra ustala datę, do której możesz się wycofać, a strona pokazuje pozostały czas.

Po tej dacie usunięcie jest ostateczne i nie możemy przywrócić postaci. Nie można usunąć postaci wystawionej na sprzedaż. Najpierw opuść gildię i dom.
$pl$),
    ('faq-payment-stolen-card', 'Someone used my card or bank account to pay in Oteryn', $en$
Contact your bank first and block the card. Then write to us through the [help page](/en/support) with the date, the amount and the payment number from your statement. Do not send the card number.

We stop the coins from that payment where possible and work with the bank. We cannot tell you which account was used, but we can pass it on to the authorities.
$en$, 'Ktoś użył mojej karty lub konta bankowego do zapłaty w Oteryn', $pl$
Najpierw skontaktuj się z bankiem i zablokuj kartę. Potem napisz do nas przez [stronę pomocy](/pl/support), podając datę, kwotę i numer płatności z wyciągu. Nie wysyłaj numeru karty.

W miarę możliwości zatrzymamy coiny z tej płatności i będziemy współpracować z bankiem. Nie możemy powiedzieć, jakiego konta użyto, ale przekażemy te dane uprawnionym służbom.
$pl$),
    ('faq-payment-chargeback', 'I had a payment reversed by my bank. What happens to my account?', $en$
The coins from that payment are taken back. If you have already spent them, the missing amount becomes a debt and further coin purchases are blocked until the matter is settled. Coins that arrive later pay off the debt first.

If you did not order the reversal, ask your bank and write to us in [a support ticket](/en/support/tickets/create). If something was wrong with a purchase, please contact us before you ask the bank, because it is usually faster.
$en$, 'Bank cofnął moją płatność. Co stanie się z kontem?', $pl$
Coiny z tej płatności zostaną odebrane. Jeśli zostały już wydane, brakująca kwota staje się długiem, a dalsze zakupy coinów są zablokowane do wyjaśnienia sprawy. Coiny, które wpłyną później, najpierw spłacają dług.

Jeśli cofnięcie nie było Twoją decyzją, zapytaj bank i napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create). Gdy z zakupem jest coś nie tak, napisz do nas, zanim zwrócisz się do banku, bo zwykle jest to szybsze.
$pl$),
    ('faq-payment-methods', 'Which payment methods can I use?', $en$
You can pay by card, BLIK and Przelewy24. The page for [buying coins](/en/shop/coins) shows the methods that work for you now. The payment itself takes place at our payment provider, so we never see your full card number.

On a test server payments work in test mode and no real money is charged.
$en$, 'Jakimi metodami mogę zapłacić?', $pl$
Możesz zapłacić kartą, BLIKIEM i przez Przelewy24. Strona [zakupu coinów](/pl/shop/coins) pokazuje metody, które działają teraz w Twoim przypadku. Sama płatność odbywa się u operatora płatności, więc nigdy nie widzimy pełnego numeru karty.

Na serwerze testowym płatności działają w trybie testowym i nie pobieramy prawdziwych pieniędzy.
$pl$),
    ('faq-payment-bank-transfer', 'Can I pay by an ordinary bank transfer?', $en$
There is no manual transfer to our account, because it is hard to match with an order. Choose Przelewy24 on the page for [buying coins](/en/shop/coins) instead and pay through your own bank online. The coins appear as soon as the payment is confirmed.

Do not send money to an account number that you got in a message. It does not come from us.
$en$, 'Czy mogę zapłacić zwykłym przelewem bankowym?', $pl$
Nie przyjmujemy ręcznych przelewów na konto, bo trudno je dopasować do zamówienia. Zamiast tego wybierz Przelewy24 na stronie [zakupu coinów](/pl/shop/coins) i zapłać przez swój bank internetowy. Coiny pojawią się po potwierdzeniu płatności.

Nie wysyłaj pieniędzy na numer konta otrzymany w wiadomości. Nie pochodzi on od nas.
$pl$),
    ('faq-payment-method-blocked', 'A payment method is missing or blocked for me', $en$
Some methods work only in certain countries, currencies or amounts. A method can also be switched off for a time by the provider. Choose another one on the page for [buying coins](/en/shop/coins).

If the page refuses every method, check that your email address is confirmed and that there is no entry in your [sanction history](/en/account/sanctions). After a change of email address, purchases can be paused for a time.
$en$, 'Metoda płatności jest niedostępna lub zablokowana', $pl$
Niektóre metody działają tylko w wybranych krajach, walutach lub kwotach. Metodę może też czasowo wyłączyć operator. Wybierz inną na stronie [zakupu coinów](/pl/shop/coins).

Jeśli strona odrzuca każdą metodę, sprawdź, czy adres e-mail jest potwierdzony i czy w [historii sankcji](/pl/account/sanctions) nic nie ma. Po zmianie adresu e-mail zakupy mogą być przez pewien czas wstrzymane.
$pl$),
    ('faq-payment-paypal', 'Can I pay with PayPal?', $en$
**Not available yet.** PayPal is not among our payment methods. You can pay by card, BLIK and Przelewy24.

If we add new methods, you will find them on the page for [buying coins](/en/shop/coins) and in the [News](/en/news).
$en$, 'Czy mogę zapłacić przez PayPal?', $pl$
**Jeszcze niedostępne.** Nie ma go wśród naszych metod płatności. Możesz zapłacić kartą, BLIKIEM i przez Przelewy24.

Nowe metody pojawią się na stronie [zakupu coinów](/pl/shop/coins) i w [Aktualnościach](/pl/news).
$pl$),
    ('faq-payment-resellers', 'Can I buy coins or codes from another shop or player?', $en$
Buy coins only in [our shop](/en/shop/coins). At the moment we have no official resellers, so offers on other websites, in chats and at auctions do not come from us.

Such coins are often bought with stolen cards. When the payment is reversed, the coins are taken back even if you paid the seller, and we cannot return your money.
$en$, 'Czy mogę kupić coiny lub kody w innym sklepie albo od gracza?', $pl$
Kupuj coiny tylko w [naszym sklepie](/pl/shop/coins). Obecnie nie mamy oficjalnych sprzedawców, więc oferty na innych stronach, czatach i aukcjach nie pochodzą od nas.

Takie coiny często kupiono kradzionymi kartami. Gdy płatność zostanie cofnięta, coiny znikną, nawet jeśli sprzedawca dostał pieniądze, a my nie możemy ich zwrócić.
$pl$),
    ('faq-payment-order', 'How does an order work, step by step?', $en$
1. Sign in and open [Buy coins](/en/shop/coins).
2. Choose a package and check the price and the account.
3. Pay at the payment provider.
4. Return to Oteryn. When the payment is confirmed, the coins are on your account.
5. Spend them in the [shop](/en/shop), for example on Premium time.

You can follow the payment in [your payments](/en/panel/payments) and the purchases in your [store orders](/en/account/store-orders).
$en$, 'Jak krok po kroku złożyć zamówienie?', $pl$
1. Zaloguj się i otwórz [Kup coiny](/pl/shop/coins).
2. Wybierz pakiet, sprawdź cenę i konto.
3. Zapłać u operatora płatności.
4. Wróć do Oteryn. Po potwierdzeniu płatności coiny są na koncie.
5. Wydaj je w [sklepie](/pl/shop), na przykład na czas Premium.

Płatność sprawdzisz w [płatnościach](/pl/panel/payments), a zakupy w [zamówieniach ze sklepu](/pl/account/store-orders).
$pl$),
    ('faq-payment-card-refused', 'My card was refused. Why?', $en$
The decision is made by your bank or the payment provider, and we do not get the exact reason. The usual causes are a typing mistake, too little money, a limit for internet payments or a missing confirmation in the bank's app.

Check the limits, try again once and then use another card or method. If your bank says that everything is fine, write to us in [a support ticket](/en/support/tickets/create) with the time of the attempt.
$en$, 'Moja karta została odrzucona. Dlaczego?', $pl$
Decyzję podejmuje bank lub operator płatności, a my nie dostajemy dokładnego powodu. Najczęściej chodzi o literówkę, brak środków, limit płatności internetowych lub brak potwierdzenia w aplikacji banku.

Sprawdź limity, spróbuj jeszcze raz, a potem użyj innej karty lub metody. Jeśli bank twierdzi, że wszystko jest w porządku, napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create) i podaj godzinę próby.
$pl$),
    ('faq-payment-not-arrived', 'I paid by online transfer and the payment is still pending', $en$
Most payments are confirmed within minutes, but a bank can take longer, especially at night, at the weekend or on a holiday. Watch the status in [your payments](/en/panel/payments) and do not pay again in the meantime.

If the money has left your bank account and nothing has changed after one working day, send us [a support ticket](/en/support/tickets/create) with the payment number and the confirmation from your bank.
$en$, 'Przelew internetowy wysłany, a płatność nadal oczekuje', $pl$
Większość płatności jest potwierdzana w kilka minut, ale bank może potrzebować więcej czasu, zwłaszcza w nocy, w weekend lub święto. Sprawdzaj stan w [płatnościach](/pl/panel/payments) i nie płać w tym czasie drugi raz.

Jeśli pieniądze zeszły z konta, a po dniu roboczym nic się nie zmieniło, wyślij [zgłoszenie do pomocy](/pl/support/tickets/create) z numerem płatności i potwierdzeniem z banku.
$pl$),
    ('faq-premium-short', 'Can I buy Premium for only a few days?', $en$
Premium is offered for 30, 90, 180 and 360 days, and the longer periods cost less per day. We do not sell shorter ones. The [shop](/en/shop) shows the offers that are open now.

You may get single Premium days as a reward, for example from a gift code or a season pass.
$en$, 'Czy mogę kupić Premium tylko na kilka dni?', $pl$
Premium jest oferowane na 30, 90, 180 i 360 dni, a dłuższe okresy kosztują mniej za dzień. Krótszych nie sprzedajemy. [Sklep](/pl/shop) pokazuje oferty dostępne teraz.

Pojedyncze dni Premium możesz dostać jako nagrodę, na przykład z kodu prezentowego lub karnetu sezonowego.
$pl$),
    ('faq-payment-for-others', 'Can I pay for somebody else?', $en$
Buy coins on your own account and send them to the other player on the [Transfer coins](/en/shop/transfer) page. New coins can have a waiting period before you may send them, so plan a gift early.

You can also use your own card on another person's account if you both agree. Never ask for or share a password to do it. If the payment is reversed later, the account that got the coins loses them.
$en$, 'Czy mogę zapłacić za kogoś innego?', $pl$
Kup coiny na swoim koncie i wyślij je drugiemu graczowi na stronie [Przekaż coiny](/pl/shop/transfer). Nowe coiny mogą mieć okres oczekiwania, zanim da się je wysłać, więc zaplanuj prezent wcześniej.

Za zgodą obu stron możesz też zapłacić swoją kartą na koncie innej osoby. Nigdy nie proś o hasło i go nie podawaj. Jeśli płatność zostanie później cofnięta, coiny straci konto, które je dostało.
$pl$),
    ('faq-payment-review', 'My payment is being checked. What does it mean?', $en$
Some payments need a closer look before we add the coins, for example when the account changed its email address recently or an earlier payment was reversed. It protects you and other players from fraud.

You do not have to do anything. If we need something, we will tell you. If the status has not changed after two working days, write to us in [a support ticket](/en/support/tickets/create).
$en$, 'Moja płatność jest sprawdzana. Co to znaczy?', $pl$
Niektóre płatności wymagają dokładniejszego sprawdzenia, zanim dodamy coiny, na przykład po niedawnej zmianie adresu e-mail lub cofnięciu wcześniejszej płatności. Chroni to Ciebie i innych graczy przed oszustwem.

Nie musisz nic robić. Jeśli będziemy czegoś potrzebować, damy znać. Gdy po dwóch dniach roboczych stan się nie zmieni, napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create).
$pl$),
    ('faq-payment-cancel-order', 'How do I cancel an order that I have not paid for?', $en$
Just do not pay. An unpaid order costs nothing, adds no coins and closes on its own. You can start a new one at any time.

If you have already paid by mistake, see [your payments](/en/panel/payments) and write to us in [a support ticket](/en/support/tickets/create) before you spend the coins.
$en$, 'Jak anulować zamówienie, za które jeszcze nie płacę?', $pl$
Wystarczy nie płacić. Nieopłacone zamówienie nic nie kosztuje, nie dodaje coinów i samo się zamknie. Nowe możesz złożyć w każdej chwili.

Jeśli płatność została wykonana przez pomyłkę, sprawdź [płatności](/pl/panel/payments) i napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create), zanim wydasz coiny.
$pl$),
    ('faq-premium-wrong-account', 'I bought Premium for the wrong account', $en$
Premium time cannot be moved between accounts, even if both are yours. Write to us in [a support ticket](/en/support/tickets/create) from the account that made the purchase as soon as you notice. The less time has been used, the more we can do, but we cannot promise a change.

Before you confirm, look at the account shown at the top of the page.
$en$, 'Premium zostało kupione na niewłaściwe konto', $pl$
Czasu Premium nie można przenosić między kontami, nawet jeśli oba są Twoje. Napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create) z konta, na którym zrobiono zakup, gdy tylko to zauważysz. Im mniej czasu zużyto, tym więcej możemy zrobić, ale nie obiecujemy zmiany.

Przed potwierdzeniem zakupu sprawdź konto widoczne u góry strony.
$pl$),
    ('faq-refund-money', 'How do I get my money back for a coin purchase?', $en$
Write to us in [a support ticket](/en/support/tickets/create) with the date and the payment number, and do not spend the coins. The [Terms of Service](/en/legal/terms) describe your right to withdraw from a purchase and the cases in which it does not apply, for example after the coins have been used.

If we accept the refund, the coins are taken off your account and the money goes back the same way it came. How long that takes depends on your bank.
$en$, 'Jak odzyskać pieniądze za zakup coinów?', $pl$
Napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create), podając datę i numer płatności, i nie wydawaj coinów. [Regulamin](/pl/legal/terms) opisuje prawo do odstąpienia od zakupu oraz przypadki, w których nie przysługuje, na przykład po użyciu coinów.

Jeśli uznamy zwrot, coiny znikną z konta, a pieniądze wrócą tą samą drogą, którą przyszły. Czas zależy od banku.
$pl$),
    ('faq-refund-recovery-key', 'Do I get money back for a recovery key?', $en$
There is nothing to refund, because the recovery key is free in Oteryn. You can create a new one at any time on the [Recovery key](/en/account/recovery-key) page.

If someone asks you to pay for a key or for getting an account back, it is a fraud. Please [report it](/en/support/reports).
$en$, 'Czy dostanę zwrot pieniędzy za klucz odzyskiwania?', $pl$
Nie ma czego zwracać, bo klucz odzyskiwania w Oteryn jest bezpłatny. Nowy możesz utworzyć w każdej chwili na stronie [Klucz odzyskiwania](/pl/account/recovery-key).

Jeśli ktoś żąda zapłaty za klucz lub odzyskanie konta, to oszustwo. [Zgłoś je](/pl/support/reports).
$pl$),
    ('faq-premium-move', 'Can I move my remaining Premium days to another account?', $en$
No. Premium days belong to the account on which they were bought and cannot be moved, divided or changed back into coins. This also applies when you sell a character: the days stay with your account.

If you want to help a friend, [send them coins](/en/shop/transfer) and let them buy Premium themselves.
$en$, 'Czy mogę przenieść pozostałe dni Premium na inne konto?', $pl$
Nie. Dni Premium należą do konta, na którym je kupiono. Nie można ich przenieść, podzielić ani zamienić z powrotem na coiny. Dotyczy to też sprzedaży postaci: dni zostają na Twoim koncie.

Jeśli chcesz pomóc znajomej osobie, [wyślij jej coiny](/pl/shop/transfer), a ona kupi Premium samodzielnie.
$pl$),
    ('faq-coins-crypto', 'Does Oteryn have tokens, NFTs or cryptocurrency?', $en$
No. Oteryn has only coins, which work inside the game and the website. They are not a cryptocurrency, cannot be exchanged for money and have no market price. We do not accept cryptocurrency as payment either.

If someone offers you an Oteryn token, it is a fraud. Do not connect your wallet and do not send money.
$en$, 'Czy Oteryn ma tokeny, NFT lub kryptowalutę?', $pl$
Nie. Oteryn ma tylko coiny, które działają w grze i na stronie. Nie są kryptowalutą, nie można ich wymienić na pieniądze i nie mają kursu. Nie przyjmujemy też płatności w kryptowalutach.

Jeśli ktoś oferuje Ci token Oteryn, to oszustwo. Nie podłączaj portfela i nie wysyłaj pieniędzy.
$pl$),
    ('faq-coins-expire', 'Can my coins expire or be deleted?', $en$
Coins do not expire. They stay on your account until you use them. They can disappear only when the account is closed, when the payment behind them is reversed, or on a [test server](/en/faq/game-test-server), where all data may be deleted.

Every change is listed in the [shop history](/en/shop/history).
$en$, 'Czy moje coiny mogą wygasnąć lub zniknąć?', $pl$
Coiny nie wygasają. Zostają na koncie, dopóki ich nie użyjesz. Znikają tylko po zamknięciu konta, cofnięciu płatności, z której pochodzą, lub na [serwerze testowym](/pl/faq/game-test-server), gdzie wszystkie dane mogą zostać usunięte.

Każdą zmianę znajdziesz w [historii sklepu](/pl/shop/history).
$pl$),
    ('faq-coins-cannot-send', 'I cannot send or gift my coins', $en$
Check these points on the [Transfer coins](/en/shop/transfer) page:

- the coins may still have a waiting period,
- the coins may be reserved for a bid or an order,
- the transfer ID may contain a mistake,
- your email address may be unconfirmed or changed recently,
- the account may have a sanction or a coin debt.

The page shows how many coins you can send now.
$en$, 'Nie mogę wysłać ani podarować coinów', $pl$
Sprawdź na stronie [Przekaż coiny](/pl/shop/transfer), czy:

- coiny nie mają jeszcze okresu oczekiwania,
- coiny nie są zarezerwowane na licytację lub zamówienie,
- identyfikator odbiorcy nie zawiera błędu,
- adres e-mail jest potwierdzony i nie był niedawno zmieniany,
- na koncie nie ma sankcji ani długu w coinach.

Strona pokazuje, ile coinów możesz wysłać teraz.
$pl$),
    ('faq-coins-wrong-account', 'I sent coins to the wrong player', $en$
A transfer is final and we cannot take the coins back from another player. Write to that player politely and ask them to return the coins.

The next time, copy the transfer ID instead of typing it and check it on the confirmation page. If you were tricked, [report the player](/en/support/reports) and describe what was agreed.
$en$, 'Coiny trafiły do niewłaściwego gracza', $pl$
Przekazanie jest ostateczne i nie możemy zabrać coinów innemu graczowi. Napisz do tej osoby uprzejmie i poproś o zwrot.

Następnym razem skopiuj identyfikator zamiast go przepisywać i sprawdź go na stronie potwierdzenia. Jeśli to było oszustwo, [zgłoś gracza](/pl/support/reports) i opisz, na co się umówiliście.
$pl$),
    ('faq-coins-market', 'Can I sell coins on the in-game market?', $en$
**Not available yet.** Coins cannot be put on the market in the game. You can use them in the [shop](/en/shop), for character auctions and to [send them to another player](/en/shop/transfer).

If you agree on an exchange for gold with someone, you do it at your own risk, because we cannot reverse a coin transfer.
$en$, 'Czy mogę sprzedać coiny na rynku w grze?', $pl$
**Jeszcze niedostępne.** Coinów nie można wystawić na rynku w grze. Możesz ich użyć w [sklepie](/pl/shop), na aukcjach postaci i [wysłać innemu graczowi](/pl/shop/transfer).

Jeśli umawiasz się z kimś na wymianę za złoto, robisz to na własne ryzyko, bo nie możemy cofnąć przekazania coinów.
$pl$),
    ('faq-store-refund-items', 'Can I return an item bought in the shop?', $en$
An item that has reached your character cannot be returned. Check the name, the number and the character before you confirm.

If the game could not deliver the item, the order is cancelled and the coins come back. See [store orders](/en/account/store-orders). If the item is different from the description, write to us in [a support ticket](/en/support/tickets/create) before you use it.
$en$, 'Czy mogę zwrócić przedmiot kupiony w sklepie?', $pl$
Przedmiotu, który trafił już do postaci, nie można zwrócić. Przed potwierdzeniem sprawdź nazwę, liczbę i postać.

Jeśli gra nie mogła dostarczyć przedmiotu, zamówienie jest anulowane, a coiny wracają. Sprawdź [zamówienia ze sklepu](/pl/account/store-orders). Gdy przedmiot różni się od opisu, napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create), zanim go użyjesz.
$pl$),
    ('faq-store-refund-service', 'Can I undo a name change or a sex change?', $en$
A completed change is not refunded. You can only buy it again to change it once more, and the old name stays reserved for 30 days, so it is not free for others at once.

If the game refuses the change, you do not pay for it and the reserved coins return. If your character lost a paid change because the game was restored from a backup, you can repeat it for free.
$en$, 'Czy mogę cofnąć zmianę imienia lub płci?', $pl$
Za wykonaną zmianę nie ma zwrotu. Możesz ją tylko kupić ponownie i zmienić jeszcze raz. Stare imię jest zarezerwowane przez 30 dni, więc nikt nie przejmie go od razu.

Jeśli gra odrzuci zmianę, nic nie płacisz, a zarezerwowane coiny wracają. Gdy postać straciła płatną zmianę, bo grę przywrócono z kopii, możesz ją powtórzyć za darmo.
$pl$),
    ('faq-store-refund-outfit', 'Can I return an outfit or a mount?', $en$
**Not available yet.** The shop does not sell outfits or mounts at the moment. We will open them only when returns work properly, and the time limit for a return will be shown with each offer.

You can already earn many outfits and mounts by playing.
$en$, 'Czy mogę zwrócić strój lub wierzchowca?', $pl$
**Jeszcze niedostępne.** Sklep nie sprzedaje obecnie strojów ani wierzchowców. Uruchomimy je dopiero wtedy, gdy zwroty będą działać poprawnie, a termin na zwrot będzie podany przy każdej ofercie.

Wiele strojów i wierzchowców możesz już zdobyć w grze.
$pl$),
    ('faq-store-refund-hireling', 'Can I return a hireling?', $en$
**Not available yet.** Hirelings are not on sale in the shop at the moment. When they are, a hireling delivered to your character will not be returnable, so read the description first.

The [hireling panel](/en/panel/hirelings) shows the helpers that your characters have.
$en$, 'Czy mogę zwrócić pomocnika domowego?', $pl$
**Jeszcze niedostępne.** Pomocnicy nie są obecnie sprzedawani w sklepie. Gdy będą, pomocnika dostarczonego do postaci nie da się zwrócić, więc najpierw przeczytaj opis.

[Panel pomocników](/pl/panel/hirelings) pokazuje tych, których mają Twoje postacie.
$pl$),
    ('faq-store-refund-world-transfer', 'Can I return a world transfer?', $en$
**Not available yet.** World transfers are not on sale. A completed transfer will not be refundable, because the character is already on the new world. If the game refuses a transfer, the coins will come back.

See also [moving a character to another world](/en/faq/character-world-transfer).
$en$, 'Czy mogę zwrócić transfer świata?', $pl$
**Jeszcze niedostępne.** Transfery nie są sprzedawane. Wykonanego transferu nie będzie można zwrócić, bo postać jest już na nowym świecie. Jeśli gra odrzuci transfer, coiny wrócą.

Zobacz też [przenoszenie postaci na inny świat](/pl/faq/character-world-transfer).
$pl$),
    ('faq-game-companion-app', 'Is there an Oteryn app for my phone?', $en$
**Not available yet.** There is no separate phone app that shows your character, map and quests while you play. The website works on a phone, so you can check your characters, the [worlds](/en/worlds), [houses](/en/houses) and [guilds](/en/guilds) there.

Do not install an "Oteryn app" from elsewhere. It does not come from us and could steal your password.
$en$, 'Czy jest aplikacja Oteryn na telefon?', $pl$
**Jeszcze niedostępne.** Nie ma osobnej aplikacji na telefon, która pokazuje postać, mapę i zadania podczas gry. Strona działa na telefonie, więc możesz tam sprawdzić swoje postacie, [światy](/pl/worlds), [domy](/pl/houses) i [gildie](/pl/guilds).

Nie instaluj „aplikacji Oteryn” z innych miejsc. Nie pochodzi od nas i może wykraść hasło.
$pl$),
    ('faq-game-companion-notifications', 'Can I get notifications about raids, auctions or my house?', $en$
You choose what we tell you about in [Notifications](/en/account/notifications). Messages about your account, purchases, auctions and houses appear on the website when the game sends them.

**Not available yet:** alerts on the phone about raids, small changes in a world and the end of offline training.
$en$, 'Czy mogę dostawać powiadomienia o rajdach, aukcjach lub domu?', $pl$
W [Powiadomieniach](/pl/account/notifications) wybierasz, o czym chcesz wiedzieć. Wiadomości o koncie, zakupach, aukcjach i domach pojawiają się na stronie, gdy przekaże je gra.

**Jeszcze niedostępne:** alerty na telefon o rajdach, małych zmianach w świecie i końcu treningu offline.
$pl$),
    ('faq-game-quest-item', 'I lost a quest item. Can I get it back?', $en$
Look in your backpacks, the depot, the inbox and the stash first. Then open the quest log and talk to the person who gave you the item, because some of them give it again.

We do not replace items that were dropped, sold or lost in a death. If an error in the game made the item disappear or a quest cannot be continued, [report the bug](/en/support/report-a-bug) with the quest, the place and the time.
$en$, 'Przedmiot z zadania zaginął. Czy mogę go odzyskać?', $pl$
Najpierw sprawdź plecaki, depozyt, skrzynkę odbiorczą i schowek. Potem otwórz dziennik zadań i porozmawiaj z osobą, od której pochodzi przedmiot, bo niektóre dają go ponownie.

Nie zwracamy przedmiotów wyrzuconych, sprzedanych ani straconych po śmierci. Jeśli przedmiot zniknął przez błąd gry lub zadania nie da się kontynuować, [zgłoś błąd](/pl/support/report-a-bug), podając zadanie, miejsce i godzinę.
$pl$),
    ('faq-game-house-get', 'How do I get a house?', $en$
Houses are sold only at public auctions. You need level 20 and Premium, and an account can have one house. Choose a free house in the [house list](/en/houses) and enter your highest bid. That amount and the first rent must be in your bank account.

The auction ends 7 days after the first bid. A bid in the last 15 minutes extends it. Rent is taken from the bank every 30 days.
$en$, 'Jak zdobyć dom?', $pl$
Domy sprzedajemy tylko na publicznych aukcjach. Potrzebujesz poziomu 20 i Premium, a konto może mieć jeden dom. Wybierz wolny dom na [liście domów](/pl/houses) i podaj najwyższą ofertę. Ta kwota oraz pierwszy czynsz muszą być na Twoim koncie bankowym w grze.

Aukcja kończy się 7 dni po pierwszej ofercie. Oferta w ostatnich 15 minutach ją przedłuża. Czynsz jest pobierany z banku co 30 dni.
$pl$),
    ('faq-game-house-bid-zero', 'I bid on a house, but the current bid is much lower. Why?', $en$
You enter the most you are willing to pay, and the auction shows only what is needed to lead. If nobody else has bid, the visible amount can be the lowest possible one. It rises when another player bids, up to your limit.

Your limit stays hidden from others. The whole limit and the first rent are reserved in your bank account until you are outbid or the auction ends.
$en$, 'Moja oferta na dom jest wysoka, a aukcja pokazuje niską. Dlaczego?', $pl$
Podajesz najwyższą kwotę, jaką chcesz zapłacić, a aukcja pokazuje tylko tyle, ile trzeba, by prowadzić. Jeśli nikt inny nie licytuje, widoczna kwota może być najniższą możliwą. Rośnie, gdy licytuje inny gracz, aż do Twojego limitu.

Inni nie widzą Twojego limitu. Cały limit i pierwszy czynsz są zarezerwowane na koncie bankowym, dopóki ktoś Cię nie przebije lub aukcja się nie skończy.
$pl$),
    ('faq-game-house-unoccupied', 'A house says that nobody lives in it. Is it free?', $en$
It means that the house has no owner now. If an auction is open, you can join it. If not, the house may just have been given up or may be waiting for the next update from the game.

The [house list](/en/houses) shows the state of each house and the end of its auction.
$en$, 'Dom jest opisany jako niezamieszkany. Czy jest wolny?', $pl$
To znaczy, że dom nie ma teraz właściciela. Jeśli trwa aukcja, możesz do niej dołączyć. Jeśli nie, dom mógł zostać przed chwilą opuszczony lub czeka na odświeżenie danych z gry.

[Lista domów](/pl/houses) pokazuje stan każdego domu i koniec jego aukcji.
$pl$),
    ('faq-game-house-remove-player', 'How do I remove a character from my house?', $en$
As the owner you can send a guest out with the house kick spell. To keep someone from coming back, take the name off the guest list, the subowner list and the lists of single doors.

Subowners can also invite guests, so check that list first if unwanted visitors keep returning.
$en$, 'Jak usunąć postać z mojego domu?', $pl$
Jako właściciel możesz wyprosić gościa zaklęciem wyrzucającym z domu. Aby nie wrócił, usuń jego imię z listy gości, listy współwłaścicieli i list poszczególnych drzwi.

Współwłaściciele też mogą zapraszać gości, więc jeśli niechciane osoby wracają, zacznij od sprawdzenia tej listy.
$pl$),
    ('faq-game-house-items-left', 'What happens to items left in a house that I give up or lose?', $en$
They are sent to the inbox at the depot of the previous owner. Nothing passes to the next owner. This applies when you move out, transfer the house or lose it because of unpaid rent.

Collect the items soon and take valuable things out before the last day, so that you know where they are.
$en$, 'Co dzieje się z przedmiotami w oddanym lub straconym domu?', $pl$
Trafiają do skrzynki odbiorczej w depozycie poprzedniego właściciela. Nic nie przechodzi na następnego. Dotyczy to wyprowadzki, przekazania domu i utraty z powodu niezapłaconego czynszu.

Odbierz je możliwie szybko, a cenne rzeczy zabierz przed ostatnim dniem, aby wiedzieć, gdzie są.
$pl$),
    ('faq-game-house-lost', 'I lost my house. Why, and can I get it back?', $en$
The usual reason is rent. It is taken from your bank account every 30 days. If there is not enough gold, you get warnings for 7 days and then the house is taken away. The house can also go to someone else after you give it up or transfer it.

We do not return houses lost in this way. Your items are in the inbox at the depot. After an eviction the account cannot get another house on that world for 30 days.
$en$, 'Dom przepadł. Dlaczego i czy mogę go odzyskać?', $pl$
Zwykle chodzi o czynsz. Co 30 dni jest pobierany z Twojego konta bankowego w grze. Gdy brakuje złota, przez 7 dni dostajesz ostrzeżenia, a potem tracisz dom. Dom może też zmienić właściciela po rezygnacji lub przekazaniu.

Nie zwracamy domów straconych w ten sposób. Przedmioty są w skrzynce odbiorczej w depozycie. Po eksmisji konto przez 30 dni nie może zdobyć innego domu na tym świecie.
$pl$),
    ('faq-game-house-won-not-received', 'I won a house auction but did not get the house', $en$
First check whether the auction has really ended, because a late bid extends it. After the end the game needs a moment to hand the house over, and the [house list](/en/houses) can lag behind.

You must still meet the conditions, such as Premium and no other house on the account. If the game says that you won and nothing changes within a day, write to us in [a support ticket](/en/support/tickets/create) with the name of the house and the world.
$en$, 'Aukcja domu wygrana, ale nie mam domu', $pl$
Sprawdź najpierw, czy aukcja naprawdę się skończyła, bo późna oferta ją przedłuża. Po zakończeniu gra potrzebuje chwili na przekazanie domu, a [lista domów](/pl/houses) może być opóźniona.

Nadal musisz spełniać warunki, czyli mieć Premium i nie mieć innego domu na koncie. Jeśli gra pokazuje wygraną, a przez dobę nic się nie zmienia, napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create), podając nazwę domu i świat.
$pl$),
    ('faq-game-house-cannot-bid', 'Why can''t I bid on a house?', $en$
Check these points:

- the character has level 20 and the account has Premium,
- no character on the account has a house or leads another house auction,
- the bank holds your highest bid and the first rent,
- the account did not lose a house through unpaid rent in the last 30 days on that world.

The character must live on the same world as the house.
$en$, 'Dlaczego nie mogę licytować domu?', $pl$
Sprawdź, czy:

- postać ma poziom 20, a konto Premium,
- żadna postać na koncie nie ma domu ani nie prowadzi w innej aukcji domu,
- w banku jest kwota najwyższej oferty i pierwszy czynsz,
- konto nie straciło na tym świecie domu przez niezapłacony czynsz w ostatnich 30 dniach.

Postać musi żyć na tym samym świecie, na którym stoi dom.
$pl$),
    ('faq-game-world-types', 'What types of game worlds are there?', $en$
- **Optional PvP:** other players cannot attack you against your will.
- **Open PvP:** players can attack each other. Unjustified kills bring skulls and penalties.
- **Hardcore PvP:** fights are free and killing is not punished.
- **Retro Open and Retro Hardcore PvP:** the same idea with older, harsher fighting rules.

Not every type has to be open at a given moment. The [world list](/en/worlds) shows what you can choose now.
$en$, 'Jakie są typy światów?', $pl$
- **Optional PvP:** inni gracze nie mogą zaatakować Cię wbrew Twojej woli.
- **Open PvP:** gracze mogą się atakować. Za nieuzasadnione zabójstwa grożą czaszki i kary.
- **Hardcore PvP:** walka jest swobodna, a zabijanie nie jest karane.
- **Retro Open i Retro Hardcore PvP:** ta sama zasada ze starszymi, ostrzejszymi regułami walki.

Nie każdy typ musi być w danej chwili otwarty. [Lista światów](/pl/worlds) pokazuje, co możesz wybrać teraz.
$pl$),
    ('faq-game-world-experimental', 'What is an experimental world?', $en$
**Not available yet.** An experimental world would try out special rules for a limited time. We have none at the moment. If one opens, its rules, its end date and what happens to the characters afterwards will be described in the [News](/en/news).

The [test server](/en/faq/game-test-server) is something else: it is for checking the game before release.
$en$, 'Czym jest świat eksperymentalny?', $pl$
**Jeszcze niedostępne.** Świat eksperymentalny służyłby do wypróbowania specjalnych zasad przez ograniczony czas. Obecnie takiego nie mamy. Jeśli powstanie, jego zasady, datę końca i dalszy los postaci opiszemy w [Aktualnościach](/pl/news).

[Serwer testowy](/pl/faq/game-test-server) to coś innego: służy do sprawdzania gry przed wydaniem.
$pl$),
    ('faq-game-prey', 'How does prey work?', $en$
Prey gives you a bonus against one kind of creature that you choose: more damage, less damage taken, more experience or better loot. You have up to three slots, and each offers a list of nine creatures. A bonus lasts for 2 hours of hunting.

You can change the list for gold or for free once every 20 hours. The gold price grows with your level. Not every slot may be open for your character.
$en$, 'Jak działa prey?', $pl$
Prey daje premię przeciwko wybranemu gatunkowi potworów: większe obrażenia, mniejsze obrażenia otrzymywane, więcej doświadczenia lub lepsze łupy. Masz do trzech miejsc, a każde proponuje listę dziewięciu potworów. Premia trwa 2 godziny polowania.

Listę możesz zmienić za złoto albo raz na 20 godzin za darmo. Cena w złocie rośnie z poziomem. Nie każde miejsce musi być dostępne dla Twojej postaci.
$pl$),
    ('faq-game-shared-experience', 'How does shared experience work?', $en$
The leader of a party can turn on shared experience, and then everyone gets part of the experience from each kill. All of these conditions must be met:

- the levels are close: the lowest is at least two thirds of the highest,
- all members are near each other, within 30 squares,
- every member has fought or healed in the last 2 minutes.

A mixed group with different vocations gets a higher bonus.
$en$, 'Jak działa dzielenie doświadczenia?', $pl$
Lider drużyny może włączyć dzielenie doświadczenia i wtedy każdy dostaje część doświadczenia za każdego potwora. Muszą być spełnione wszystkie warunki:

- poziomy są zbliżone: najniższy to co najmniej dwie trzecie najwyższego,
- wszyscy są blisko siebie, w zasięgu 30 pól,
- każda osoba walczyła lub leczyła w ostatnich 2 minutach.

Drużyna złożona z różnych profesji dostaje większą premię.
$pl$),
    ('faq-game-shared-experience-unequal', 'Why does each party member get a different amount of experience?', $en$
The shared part is equal, but personal bonuses are added to it. Stamina, prey, boosts and the daily boosted creature can differ between players.

If someone gets nothing, one of the conditions is not met, for example this person is too far away or has not fought for 2 minutes. See [how shared experience works](/en/faq/game-shared-experience).
$en$, 'Dlaczego każdy w drużynie dostaje inną ilość doświadczenia?', $pl$
Część wspólna jest równa, ale dochodzą do niej osobiste premie. Wytrzymałość, prey, wzmocnienia i stwór dnia mogą się różnić u każdego gracza.

Jeśli ktoś nie dostaje nic, nie jest spełniony któryś z warunków, na przykład ta osoba stoi za daleko lub nie walczyła od 2 minut. Zobacz, [jak działa dzielenie doświadczenia](/pl/faq/game-shared-experience).
$pl$),
    ('faq-game-damage-types', 'What types of damage are there?', $en$
There are physical, fire, ice, energy, earth, holy and death damage. Some creatures also drain life or mana. Every creature is weak against some types and resists others, so choose your weapon, spells and runes to match.

Armour and shields work mainly against physical attacks. Other types are reduced by equipment with the right protection, which you see in the description of the item.
$en$, 'Jakie są rodzaje obrażeń?', $pl$
Są obrażenia fizyczne, od ognia, lodu, energii, ziemi, święte i od śmierci. Niektóre potwory wysysają też życie lub manę. Każdy potwór jest słaby na jedne rodzaje i odporny na inne, więc dobieraj do niego broń, zaklęcia i runy.

Pancerz i tarcza działają głównie przeciw atakom fizycznym. Inne obrażenia zmniejsza wyposażenie z odpowiednią ochroną, którą widać w opisie przedmiotu.
$pl$),
    ('faq-game-secure-mode', 'What is secure mode?', $en$
Secure mode stops you from attacking other players by accident, for example with a spell that hits a whole area. Keep it on unless you really want to fight. You will find it in the combat controls of the client.

With secure mode off, killing another player without a reason can give you a skull on worlds with Open PvP.
$en$, 'Czym jest tryb bezpieczny?', $pl$
Tryb bezpieczny chroni przed przypadkowym zaatakowaniem innego gracza, na przykład zaklęciem działającym na obszar. Miej go włączonego, chyba że naprawdę chcesz walczyć. Znajdziesz go w ustawieniach walki w kliencie.

Gdy jest wyłączony, zabicie innego gracza bez powodu może dać Ci czaszkę na światach Open PvP.
$pl$),
    ('faq-game-skulls', 'What do the skulls next to a character mean?', $en$
A white skull marks someone who attacked another player. A red skull appears after 3 unjustified kills in 24 hours, 5 in 7 days or 10 in 30 days, and lasts 30 days. A black skull needs twice as many kills and lasts 45 days.

With a red or black skull you lose all your items when you die, and blessings do not protect them. Helping in a kill counts as half.
$en$, 'Co oznaczają czaszki przy postaci?', $pl$
Biała czaszka oznacza osobę, która zaatakowała innego gracza. Czerwona pojawia się po 3 nieuzasadnionych zabójstwach w ciągu 24 godzin, 5 w ciągu 7 dni lub 10 w ciągu 30 dni i trwa 30 dni. Czarna wymaga dwa razy więcej zabójstw i trwa 45 dni.

Z czerwoną lub czarną czaszką po śmierci tracisz wszystkie przedmioty, a błogosławieństwa ich nie chronią. Pomoc w zabójstwie liczy się jako połowa.
$pl$),
    ('faq-game-death-penalty', 'What do I lose when my character dies?', $en$
You lose part of your experience and may lose items. Promotion and each blessing lower the loss of experience. Blessings also protect your items, unless you have a red or black skull. Your skills do not drop.

You wake up in the temple of your home town. Get your blessings again before the next hunt, because a death uses them up.
$en$, 'Co tracę, gdy moja postać zginie?', $pl$
Tracisz część doświadczenia i możesz stracić przedmioty. Promocja i każde błogosławieństwo zmniejszają utratę doświadczenia. Błogosławieństwa chronią też przedmioty, chyba że masz czerwoną lub czarną czaszkę. Umiejętności nie spadają.

Budzisz się w świątyni w swoim mieście. Przed następnym polowaniem odnów błogosławieństwa, bo śmierć je zużywa.
$pl$),
    ('faq-game-titles', 'What are titles?', $en$
A title is a short text that you can show next to the name of your character. You earn titles for achievements in the game, and some of them last only while you hold a position, for example in a ranking.

You choose the title in the character window in the client. The number of titles is still growing.
$en$, 'Czym są tytuły?', $pl$
Tytuł to krótki tekst, który możesz pokazać przy imieniu postaci. Tytuły zdobywasz za osiągnięcia w grze, a niektóre działają tylko tak długo, jak zajmujesz dane miejsce, na przykład w rankingu.

Tytuł wybierasz w oknie postaci w kliencie. Ich lista wciąż rośnie.
$pl$),
    ('faq-account-badges', 'What are badges, and why are mine not visible?', $en$
Badges show, for example, how long your account has existed and how much Premium time you have used. Choose the ones to display on the [Badges](/en/account/badges) page.

If a badge is not visible, check that you saved your choice, that your email address is confirmed and that your profile is not hidden in [Account privacy](/en/account/privacy). When the game data is out of date, we wait before showing new ones.
$en$, 'Czym są odznaki i dlaczego moich nie widać?', $pl$
Odznaki pokazują na przykład wiek konta i wykorzystany czas Premium. Na stronie [Odznaki](/pl/account/badges) wybierasz te, które chcesz pokazać.

Jeśli odznaki nie widać, sprawdź, czy wybór jest zapisany, adres e-mail potwierdzony, a profil nie jest ukryty w [Prywatności konta](/pl/account/privacy). Gdy dane z gry są nieaktualne, nowe odznaki pokazujemy z opóźnieniem.
$pl$),
    ('faq-game-guild-join', 'I want to join a guild, but it does not work', $en$
You join a guild with an invitation from its leader or a vice leader. Write to one of them in the game or find the guild in the [guild list](/en/guilds). An invitation is valid for 30 days.

Your character must live on the same world and cannot belong to another guild. Leave the old one first.
$en$, 'Chcę dołączyć do gildii, ale się nie udaje', $pl$
Do gildii dołączasz na zaproszenie lidera lub zastępcy. Napisz do nich w grze lub znajdź gildię na [liście gildii](/pl/guilds). Zaproszenie jest ważne 30 dni.

Postać musi żyć na tym samym świecie i nie może należeć do innej gildii. Najpierw opuść poprzednią.
$pl$),
    ('faq-game-guild-disband', 'Why will my guild be disbanded?', $en$
A guild needs a leader and at least four vice leaders. A new guild has 3 days to find them. If an existing guild has too few, it gets 14 days to fix this and is then disbanded.

Promote members to vice leader in time. The leader cannot simply leave, but has to pass the leadership on first.
$en$, 'Dlaczego moja gildia zostanie rozwiązana?', $pl$
Gildia potrzebuje lidera i co najmniej czterech zastępców. Nowa ma 3 dni, aby ich znaleźć. Gdy w istniejącej jest ich za mało, ma 14 dni na uzupełnienie, a potem zostaje rozwiązana.

Awansuj członków na zastępców na czas. Lider nie może po prostu odejść, musi najpierw przekazać przywództwo.
$pl$),
    ('faq-game-loyalty', 'What is the loyalty system?', $en$
It rewards players who support Oteryn for a long time. Used Premium time gives your account loyalty points, and at certain amounts your skills get a small bonus. The bonus works for all characters of the account while you have Premium.

Your [Premium page](/en/panel/premium) shows your Premium history.
$en$, 'Czym jest system lojalnościowy?', $pl$
Nagradza graczy, którzy wspierają Oteryn od dawna. Wykorzystany czas Premium daje kontu punkty lojalności, a po przekroczeniu progów umiejętności dostają małą premię. Działa ona na wszystkich postaciach konta, gdy masz Premium.

Historię Premium zobaczysz na [stronie Premium](/pl/panel/premium).
$pl$),
    ('faq-game-daily-reward', 'How do daily rewards work?', $en$
Once a day you can collect a reward at a reward shrine, which you will find in the temples. The rewards form a cycle of seven days, and collecting them day after day builds a streak.

A new day starts with the server save. If you miss a day, the streak can be lost. The daily reward window in the client shows what you get today.
$en$, 'Jak działają nagrody dzienne?', $pl$
Raz dziennie możesz odebrać nagrodę przy kapliczce nagród, którą znajdziesz w świątyniach. Nagrody tworzą cykl siedmiu dni, a odbieranie ich dzień po dniu buduje serię.

Nowy dzień zaczyna się po zapisie serwera. Pominięty dzień może przerwać serię. Okno nagród dziennych w kliencie pokazuje, co dostaniesz dzisiaj.
$pl$),
    ('faq-game-offline-training', 'How do I train while I am offline?', $en$
Your character can train skills while you are logged out. Choose the skill in the game, for example in a bed in your house, and log out that way. The first 10 minutes do not count, and the time is taken from your store of offline training.

You can train online too, with exercise weapons on a training dummy.
$en$, 'Jak trenować, gdy nie gram?', $pl$
Postać może trenować umiejętności, gdy nie jesteś w grze. Wybierz umiejętność w grze, na przykład przy łóżku w swoim domu, i w ten sposób się wyloguj. Pierwsze 10 minut się nie liczy, a czas pochodzi z puli treningu offline.

Możesz też trenować podczas gry, używając broni treningowej na manekinie.
$pl$),
    ('faq-game-forge', 'What is the Exaltation Forge?', $en$
In the forge you strengthen equipment. Fusion joins two equal items to raise the tier of one, and transfer moves a tier to another item. You need dust, slivers and exalted cores, which come from influenced and fiendish creatures.

Fusion can fail and you can lose an item. The window shows the chance and the cost before you confirm. We cannot undo the result.
$en$, 'Czym jest Exaltation Forge?', $pl$
W kuźni wzmacniasz wyposażenie. Fuzja łączy dwa takie same przedmioty, aby podnieść poziom jednego, a transfer przenosi poziom na inny przedmiot. Potrzebujesz pyłu, odłamków i rdzeni, które pochodzą z wyjątkowych potworów (influenced i fiendish).

Fuzja może się nie udać i wtedy możesz stracić przedmiot. Okno pokazuje szansę i koszt przed potwierdzeniem. Nie możemy cofnąć wyniku.
$pl$),
    ('faq-game-parcel', 'My parcel or letter has not arrived', $en$
Check the label: it needs the exact name of the character on the first line and the town on the second. Parcels and letters arrive in the inbox at the depot. A wrong name or town means that the parcel cannot be delivered, and it stays where it was posted.

We cannot return items from a parcel sent to the wrong character. Send valuable things only after checking the name twice.
$en$, 'Paczka lub list nie dociera', $pl$
Sprawdź etykietę: w pierwszym wierszu musi być dokładne imię postaci, a w drugim miasto. Paczki i listy trafiają do skrzynki odbiorczej w depozycie. Z błędnym imieniem lub miastem paczka nie zostanie dostarczona i zostaje tam, gdzie ją wysłano.

Nie możemy zwrócić rzeczy z paczki wysłanej do niewłaściwej postaci. Cenne przedmioty wysyłaj dopiero po podwójnym sprawdzeniu imienia.
$pl$),
    ('faq-game-item-dustbin', 'I threw a valuable item away. Can you return it?', $en$
No. An item put into a dustbin, water or lava is destroyed at once, and we do not restore it. The same applies to items that were left on the ground, sold or used by mistake.

Keep valuable things in the depot and be careful when you move items near a dustbin.
$en$, 'Cenny przedmiot trafił do śmietnika. Czy go zwrócicie?', $pl$
Nie. Przedmiot wrzucony do śmietnika, wody lub lawy od razu znika i go nie przywracamy. Dotyczy to też rzeczy zostawionych na ziemi, sprzedanych lub użytych przez pomyłkę.

Cenne rzeczy trzymaj w depozycie i uważaj przy przesuwaniu przedmiotów obok śmietnika.
$pl$),
    ('faq-game-screenshots', 'How do I take a screenshot, and where is it saved?', $en$
Press Print Screen. The client saves the picture in the screenshots folder next to its settings. With Ctrl+Shift+F10 you choose what a picture shows and whether the client should take one by itself when you gain a level, die or earn an achievement.

The automatic pictures are off until you agree. The files stay on your computer, and nothing is sent to us.
$en$, 'Jak zrobić zrzut ekranu i gdzie jest zapisywany?', $pl$
Naciśnij Print Screen. Klient zapisze obraz w folderze ze zrzutami obok swoich ustawień. Skrótem Ctrl+Shift+F10 wybierasz, co ma być na obrazie i czy klient ma robić go sam po awansie, śmierci lub zdobyciu osiągnięcia.

Automatyczne zrzuty są wyłączone, dopóki się nie zgodzisz. Pliki zostają na Twoim komputerze i nic nie jest do nas wysyłane.
$pl$),
    ('faq-game-stamina', 'What is stamina?', $en$
Stamina shows how long your character can hunt with full gains. The maximum is 42 hours, and it goes down only when you get experience from creatures.

- In the top 3 hours you get bonus experience if you have Premium.
- In the last 14 hours you get half the experience, and creatures drop no loot for you.

It returns when you are logged out: after the first 10 minutes you get 1 minute for every 3 minutes, and in the top 3 hours for every 6.
$en$, 'Czym jest wytrzymałość?', $pl$
Wytrzymałość pokazuje, jak długo postać może polować z pełnymi zyskami. Maksimum to 42 godziny, a ubywa jej tylko wtedy, gdy dostajesz doświadczenie za potwory.

- W najwyższych 3 godzinach z Premium dostajesz więcej doświadczenia.
- W ostatnich 14 godzinach dostajesz połowę doświadczenia, a potwory nie zostawiają Ci łupów.

Odnawia się po wylogowaniu: po pierwszych 10 minutach dostajesz 1 minutę za każde 3 minuty, a w najwyższych 3 godzinach za każde 6.
$pl$),
    ('faq-game-soul-points', 'What are soul points?', $en$
You need soul points to make runes and for some other magic. The maximum is 100, or 200 with a promotion and active Premium.

They return for a few minutes after you defeat a creature that gives at least as much experience as your level: one point every 2 minutes, or every 15 seconds for promoted characters.
$en$, 'Czym są punkty duszy?', $pl$
Punkty duszy są potrzebne do tworzenia run i niektórych innych czarów. Maksimum to 100 lub 200 z promocją i aktywnym Premium.

Odnawiają się przez kilka minut po pokonaniu potwora, który daje co najmniej tyle doświadczenia, ile wynosi Twój poziom: jeden punkt co 2 minuty, a u postaci z promocją co 15 sekund.
$pl$),
    ('faq-game-safe-trade', 'How do I trade safely with another player?', $en$
Always use the trade window. Both of you see the offered items, and nothing changes hands until both accept. Look at each item in the window, because similar names can hide a worthless copy. The window closes after 2 minutes without activity.

Do not put items on the ground and do not hand anything over "for a moment". We do not return items given away voluntarily, even if the other player broke a promise.
$en$, 'Jak bezpiecznie handlować z innym graczem?', $pl$
Zawsze używaj okna handlu. Obie strony widzą oferowane przedmioty i nic nie zmienia właściciela, dopóki obie nie zaakceptują. Obejrzyj każdy przedmiot w oknie, bo podobna nazwa może ukrywać bezwartościową rzecz. Okno zamyka się po 2 minutach bezczynności.

Nie kładź przedmiotów na ziemi i nie oddawaj niczego „na chwilę”. Nie zwracamy rzeczy oddanych dobrowolnie, nawet jeśli druga osoba nie dotrzymała słowa.
$pl$),
    ('faq-game-marriage', 'Can characters get married or divorced?', $en$
**Not available yet.** Weddings are planned but do not work in the game at the moment. When they start, we will describe the ceremony, what you need for it and how to end a marriage in the [News](/en/news).
$en$, 'Czy postacie mogą wziąć ślub lub rozwód?', $pl$
**Jeszcze niedostępne.** Śluby są planowane, ale obecnie nie działają w grze. Gdy ruszą, w [Aktualnościach](/pl/news) opiszemy ceremonię, potrzebne rzeczy i sposób zakończenia małżeństwa.
$pl$),
    ('faq-game-vocation', 'When and how do I choose a vocation?', $en$
You choose the vocation in the game. When you [create a character](/en/account/characters/new), you set only the name, sex and world, and the vocation comes later on your journey. On some worlds the form may still ask for it.

The vocations are knight, paladin, sorcerer, druid and monk. The choice is permanent, so ask about each one before you decide.
$en$, 'Kiedy i jak wybieram profesję?', $pl$
Profesję wybierasz w grze. Gdy [tworzysz postać](/pl/account/characters/new), ustalasz tylko imię, płeć i świat, a profesja przychodzi później w trakcie podróży. Na niektórych światach formularz może jeszcze o nią pytać.

Do wyboru są rycerz, paladyn, czarnoksiężnik, druid i mnich. Wybór jest stały, więc przed decyzją dowiedz się więcej o każdej z nich.
$pl$),
    ('faq-game-test-server-password', 'The test server does not accept my password', $en$
A test server has its own accounts. An account from another Oteryn server does not work there, so [create a new one](/en/register) on the website that shows the test notice.

Accounts on a test server can also be deleted during tests. If yours worked yesterday and does not today, register again. Use a password that you do not use anywhere else.
$en$, 'Serwer testowy nie przyjmuje mojego hasła', $pl$
Serwer testowy ma własne konta. Konto z innego serwera Oteryn tam nie działa, więc [załóż nowe](/pl/register) na stronie z informacją o testach.

Konta na serwerze testowym mogą być też usuwane w trakcie testów. Jeśli wczoraj działało, a dziś nie, zarejestruj się ponownie. Użyj hasła, którego nie masz nigdzie indziej.
$pl$),
    ('faq-game-test-server-premium', 'Do I have my Premium time and coins on the test server?', $en$
No. The test server is separate, so Premium time, coins and characters are not copied to it or from it. You can buy them there in test mode, which costs no real money.

Nothing that you get on the test server will move to a normal world.
$en$, 'Czy na serwerze testowym mam swoje Premium i coiny?', $pl$
Nie. Serwer testowy jest oddzielny, więc czas Premium, coiny i postacie nie są kopiowane w żadną stronę. Możesz je tam kupić w trybie testowym, który nie kosztuje prawdziwych pieniędzy.

Nic z serwera testowego nie przejdzie na zwykły świat.
$pl$),
    ('faq-premium-promotion', 'What is a promotion and how do I get it?', $en$
A promotion turns your character into a stronger form of its vocation. You lose less experience when you die, and health, mana and soul points return faster. You need level 20, Premium and 20,000 gold.

Ask a ruler for it, for example King Tibianus or Queen Eloise. You buy it once for each character.
$en$, 'Czym jest promocja i jak ją zdobyć?', $pl$
Promocja zmienia postać w silniejszą wersję jej profesji. Po śmierci tracisz mniej doświadczenia, a zdrowie, mana i punkty duszy odnawiają się szybciej. Potrzebujesz poziomu 20, Premium i 20 000 złota.

Poproś o nią władcę, na przykład King Tibianus lub Queen Eloise. Kupujesz ją raz dla każdej postaci.
$pl$),
    ('faq-premium-ends-area', 'What if my Premium ends while I am in a Premium area?', $en$
Your character is not lost. The next time you log in, the game moves you to a place that is open without Premium. The items you carry stay with you.

Things in a depot of a Premium town are safe, but you can reach them there only with Premium.
$en$, 'Co jeśli Premium skończy się, gdy jestem w strefie Premium?', $pl$
Nie tracisz postaci. Przy następnym logowaniu gra przeniesie ją do miejsca dostępnego bez Premium. Przedmioty, które nosisz, zostają przy Tobie.

Rzeczy w depozycie miasta Premium są bezpieczne, ale tam dotrzesz do nich dopiero z Premium.
$pl$),
    ('faq-premium-ends', 'What happens when my Premium time runs out?', $en$
You keep your characters, levels, items and gold. The Premium benefits stop: Premium areas, some spells and mounts, bonus experience from stamina and the effects of a promotion. The promotion itself stays and works again when you renew.

If you have a house, renew in time, because owning one needs Premium. The end date is on your [Premium page](/en/panel/premium).
$en$, 'Co się dzieje, gdy skończy się mój czas Premium?', $pl$
Zachowujesz postacie, poziomy, przedmioty i złoto. Kończą się korzyści Premium: strefy Premium, część zaklęć i wierzchowców, premia doświadczenia z wytrzymałości i działanie promocji. Sama promocja zostaje i znów działa po odnowieniu.

Jeśli masz dom, odnów Premium na czas, bo jest potrzebne do jego posiadania. Datę końca znajdziesz na [stronie Premium](/pl/panel/premium).
$pl$),
    ('faq-client-anticheat', 'Does Oteryn use BattlEye or another anti-cheat program?', $en$
No. The Oteryn client does not install a separate anti-cheat program or a system driver. The game server decides the result of every action, so changing the client gives no real advantage.

Bots and modified clients are still forbidden. If you see a message about BattlEye, it does not come from Oteryn. See [bots and helper programs](/en/faq/rules-bots).
$en$, 'Czy Oteryn używa BattlEye lub innego programu przeciw oszustom?', $pl$
Nie. Klient Oteryn nie instaluje osobnego programu tego typu ani sterownika systemowego. O wyniku każdej akcji decyduje serwer gry, więc zmienianie klienta nie daje prawdziwej przewagi.

Boty i zmodyfikowane klienty są jednak zakazane. Komunikat o BattlEye nie pochodzi od Oteryn. Zobacz [boty i programy pomocnicze](/pl/faq/rules-bots).
$pl$),
    ('faq-client-data-collected', 'What data does the client collect about my computer?', $en$
The client needs your account, the game version and your system to sign you in and update itself. It keeps logs and crash files on your computer. After a crash it shows you the report first, and nothing is sent automatically.

The [Privacy Policy](/en/legal/privacy) describes what we store on our servers and for how long.
$en$, 'Jakie dane o komputerze zbiera klient?', $pl$
Klient korzysta z konta, wersji gry i rodzaju systemu, aby Cię zalogować i się aktualizować. Dzienniki i pliki po awarii trzyma na Twoim komputerze. Po awarii najpierw pokazuje raport i nic nie wysyła automatycznie.

[Polityka prywatności](/pl/legal/privacy) opisuje, co i jak długo przechowujemy na serwerach.
$pl$),
    ('faq-client-blocked-antivirus', 'My antivirus blocks the client or says it could not be verified', $en$
Download the client only from our [download page](/en/download) and compare the checksum shown there. If it matches, the file is the one we published, and you can allow it in your antivirus program.

If the checksum is different, delete the file and do not open it. Then tell us about it in [a support ticket](/en/support/tickets/create).
$en$, 'Antywirus blokuje klienta lub nie może go zweryfikować', $pl$
Pobieraj klienta tylko z naszej [strony pobierania](/pl/download) i porównaj podaną tam sumę kontrolną. Jeśli się zgadza, to plik opublikowany przez nas i możesz zezwolić na niego w antywirusie.

Jeśli suma jest inna, usuń plik i go nie otwieraj. Potem daj nam znać w [zgłoszeniu do pomocy](/pl/support/tickets/create).
$pl$),
    ('faq-client-report-bug', 'How do I report a bug in the game or on the website?', $en$
In the client press Ctrl+Shift+F12 and choose what is wrong: the map, a text, the client or something else. For the website follow the [bug reporting guide](/en/support/report-a-bug).

Tell us what you did, what you expected, what happened, on which world and when. A picture helps. If the bug gives an advantage, do not use it and do not describe it in public.
$en$, 'Jak zgłosić błąd w grze lub na stronie?', $pl$
W kliencie naciśnij Ctrl+Shift+F12 i wybierz, czego dotyczy błąd: mapy, tekstu, klienta czy czegoś innego. W sprawie strony skorzystaj z [poradnika zgłaszania błędów](/pl/support/report-a-bug).

Napisz, co było robione, czego oczekujesz, co się stało, na którym świecie i kiedy. Pomoże zrzut ekranu. Jeśli błąd daje przewagę, nie korzystaj z niego i nie opisuj go publicznie.
$pl$),
    ('faq-client-report-crash', 'How do I report a crash of the client?', $en$
Start the client again. It offers a crash report, shows you its contents and asks before it saves the file on your computer. The message says where the file is.

Attach the file to [a support ticket](/en/support/tickets/create) and add what you were doing, your system and graphics card. The report is never sent by itself.
$en$, 'Jak zgłosić awarię klienta?', $pl$
Uruchom klienta ponownie. Zaproponuje raport o awarii, pokaże jego treść i zapyta, zanim zapisze plik na komputerze. Komunikat poda, gdzie jest plik.

Dołącz go do [zgłoszenia do pomocy](/pl/support/tickets/create) i dopisz, co działo się przed awarią, jaki masz system i kartę graficzną. Raport nigdy nie wysyła się sam.
$pl$),
    ('faq-client-compensation', 'I lost something because of a crash or a disconnect. Will you replace it?', $en$
We do not return items, experience or time lost through a crash, a disconnect or a server problem. We cannot tell every case apart reliably, and the same rule applies to everyone.

If a server failure affects a whole world, we may decide on something for all its players and announce it in the [News](/en/news). Please still [report the problem](/en/support/report-a-bug), so that we can fix it.
$en$, 'Awaria lub rozłączenie kosztowały mnie stratę. Czy ją wyrównacie?', $pl$
Nie zwracamy przedmiotów, doświadczenia ani czasu straconych przez awarię, rozłączenie lub problem z serwerem. Nie da się wiarygodnie rozróżnić każdego przypadku, a zasada jest taka sama dla wszystkich.

Jeśli awaria serwera dotknie cały świat, możemy zdecydować o czymś dla wszystkich jego graczy i ogłosić to w [Aktualnościach](/pl/news). Mimo to [zgłoś problem](/pl/support/report-a-bug), abyśmy mogli go naprawić.
$pl$),
    ('faq-client-maintenance', 'The client says that the server is down for maintenance', $en$
The world is closed for a short time, usually for the daily server save or an update. Wait a few minutes and try again. The [world list](/en/worlds) shows when it is back, and longer breaks are announced in the [News](/en/news).

If others are playing on that world and you still see the message, restart the client and install the current version from the [download page](/en/download).
$en$, 'Klient pokazuje, że trwa przerwa techniczna', $pl$
Świat jest na krótko zamknięty, zwykle z powodu codziennego zapisu serwera lub aktualizacji. Poczekaj kilka minut i spróbuj ponownie. [Lista światów](/pl/worlds) pokaże, kiedy wróci, a dłuższe przerwy ogłaszamy w [Aktualnościach](/pl/news).

Jeśli inni grają na tym świecie, a Ty nadal widzisz komunikat, uruchom klienta ponownie i zainstaluj aktualną wersję ze [strony pobierania](/pl/download).
$pl$),
    ('faq-client-too-many-attempts', 'I am blocked for a time after wrong passwords', $en$
After several failed attempts we stop further ones for a while, so that nobody can guess your password. Wait and do not keep trying, because every attempt can make the wait longer. Others on the same internet connection may be affected too.

Use the time to set a new password through [Forgot password](/en/forgot-password). If you did not try to sign in yourself, turn on [two-factor authentication](/en/mfa).
$en$, 'Logowanie zablokowane na jakiś czas po błędnych hasłach', $pl$
Po kilku nieudanych próbach na pewien czas wstrzymujemy kolejne, aby nikt nie mógł odgadnąć hasła. Poczekaj i nie próbuj dalej, bo każda próba może wydłużyć czekanie. Może to też dotyczyć innych osób na tym samym łączu.

W tym czasie możesz ustawić nowe hasło na stronie [Nie pamiętam hasła](/pl/forgot-password). Jeśli ktoś inny próbował się zalogować, włącz [uwierzytelnianie dwuskładnikowe](/pl/mfa).
$pl$),
    ('faq-client-no-connection', 'The client cannot connect to the server', $en$
1. Check in the [world list](/en/worlds) that the world is online.
2. Open another website to check your internet connection.
3. Allow the Oteryn client in your firewall and antivirus program.
4. Turn off a VPN or proxy, or try another network, such as your phone.
5. Restart the router and the computer.

If only Oteryn does not work, write to us in [a support ticket](/en/support/tickets/create) with the exact message, your country and your internet provider.
$en$, 'Klient nie może połączyć się z serwerem', $pl$
1. Sprawdź na [liście światów](/pl/worlds), czy świat działa.
2. Otwórz inną stronę, aby sprawdzić internet.
3. Zezwól klientowi Oteryn w zaporze i antywirusie.
4. Wyłącz VPN lub proxy albo spróbuj innej sieci, na przykład z telefonu.
5. Uruchom ponownie router i komputer.

Jeśli nie działa tylko Oteryn, napisz do nas w [zgłoszeniu do pomocy](/pl/support/tickets/create), podając dokładny komunikat, kraj i dostawcę internetu.
$pl$),
    ('faq-client-windows-start', 'The Windows client does not start', $en$
Download the package for Windows again from the [download page](/en/download) and unpack all files to a new folder that you can write to, not inside the ZIP file. Then start the client from there.

Update Windows and the driver of your graphics card. If Windows shows a warning, check that the file comes from our page. If the window closes at once, start it again and look for a [crash report](/en/faq/client-report-crash).
$en$, 'Klient dla Windows się nie uruchamia', $pl$
Pobierz ponownie pakiet dla Windows ze [strony pobierania](/pl/download) i rozpakuj wszystkie pliki do nowego folderu, w którym możesz zapisywać, a nie wewnątrz pliku ZIP. Uruchom klienta stamtąd.

Zaktualizuj Windows i sterownik karty graficznej. Gdy Windows pokaże ostrzeżenie, sprawdź, czy plik pochodzi z naszej strony. Jeśli okno od razu się zamyka, uruchom klienta jeszcze raz i poszukaj [raportu o awarii](/pl/faq/client-report-crash).
$pl$),
    ('faq-client-kicked', 'Why was I kicked from the game?', $en$
The game warns you after 15 minutes without activity and logs you out a minute later. A lost connection, a server save, a second login with the same account or a decision of the staff can also end your session.

If you lose the connection in a fight, your character stays in the game for a time and can be attacked. Check your [sanction history](/en/account/sanctions) if you cannot get back in.
$en$, 'Dlaczego gra mnie wyrzuciła?', $pl$
Po 15 minutach bez aktywności gra ostrzega, a minutę później wylogowuje. Sesję może też zakończyć utrata połączenia, zapis serwera, drugie logowanie na to samo konto lub decyzja obsługi.

Jeśli połączenie zniknie podczas walki, postać zostaje przez pewien czas w grze i można ją atakować. Gdy nie możesz wrócić, sprawdź [historię sankcji](/pl/account/sanctions).
$pl$),
    ('faq-client-cpu', 'The client uses a lot of processor power or battery', $en$
Limit the number of frames per second in the graphics settings of the client, make the window smaller and turn off effects that you do not need. Close other programs that use the graphics card.

On a laptop check that the client uses the faster graphics card and that the computer is not in power saving mode. A current graphics driver often helps the most.
$en$, 'Klient mocno obciąża procesor lub baterię', $pl$
W ustawieniach grafiki klienta ogranicz liczbę klatek na sekundę, zmniejsz okno i wyłącz zbędne efekty. Zamknij inne programy, które korzystają z karty graficznej.

Na laptopie sprawdź, czy klient używa szybszej karty graficznej, a komputer nie działa w trybie oszczędzania energii. Najczęściej pomaga aktualny sterownik karty.
$pl$),
    ('faq-client-settings-folder', 'Where are my settings and map saved, and how do I copy them?', $en$
The client keeps its settings, the explored map, screenshots and logs in its own folder of your user account, separate from the program. That is why they stay after an update.

To move them, close the client, copy the whole folder to the same place on the other computer and then start the client there. Never copy files from strangers.
$en$, 'Gdzie są zapisane ustawienia i mapa oraz jak je skopiować?', $pl$
Klient trzyma ustawienia, odkrytą mapę, zrzuty ekranu i dzienniki we własnym folderze Twojego konta użytkownika, oddzielnie od programu. Dzięki temu zostają po aktualizacji.

Aby je przenieść, zamknij klienta, skopiuj cały folder w to samo miejsce na drugim komputerze i dopiero wtedy uruchom tam klienta. Nigdy nie kopiuj plików od nieznajomych.
$pl$),
    ('faq-client-linux', 'How do I install and start the Linux client?', $en$
1. Download the Linux package from the [download page](/en/download).
2. Unpack it with your file manager or with `tar` in a terminal.
3. Open the folder and start the client. If the system refuses, allow the file to run as a program in its properties.

You need a working graphics driver with Vulkan or OpenGL. On Linux you update by downloading the new package.
$en$, 'Jak zainstalować i uruchomić klienta dla Linuksa?', $pl$
1. Pobierz pakiet dla Linuksa ze [strony pobierania](/pl/download).
2. Rozpakuj go w menedżerze plików lub poleceniem `tar` w terminalu.
3. Otwórz folder i uruchom klienta. Jeśli system odmawia, we właściwościach pliku zezwól na uruchamianie go jako programu.

Potrzebny jest działający sterownik graficzny z obsługą Vulkan lub OpenGL. W Linuksie aktualizujesz klienta, pobierając nowy pakiet.
$pl$),
    ('faq-client-linux-graphics', 'How do I check hardware acceleration on Linux?', $en$
If the client is very slow, the system may be drawing without the graphics card. Run `vulkaninfo --summary` or `glxinfo -B` in a terminal. The name of your graphics card should be there. If you see "llvmpipe", the processor does the work instead.

Install the driver recommended for your card by your distribution and restart the computer.
$en$, 'Jak sprawdzić akcelerację sprzętową w Linuksie?', $pl$
Jeśli klient działa bardzo wolno, system może rysować bez karty graficznej. Uruchom w terminalu `vulkaninfo --summary` lub `glxinfo -B`. Powinna tam być nazwa Twojej karty. Jeśli widzisz „llvmpipe”, pracę wykonuje procesor.

Zainstaluj sterownik zalecany dla karty przez Twoją dystrybucję i uruchom komputer ponownie.
$pl$),
    ('faq-client-linux-keyboard', 'Special letters or the ALT and CTRL keys do not work on Linux', $en$
The window manager may be using ALT and CTRL for its own shortcuts, for example to move windows. Change or turn off those shortcuts in the settings of your desktop, or choose others in the client.

For special letters check the keyboard layout and the input method of the system. If they work in other programs but not in the client, [report the bug](/en/support/report-a-bug) with the name of your distribution and desktop.
$en$, 'W Linuksie nie działają polskie znaki albo klawisze ALT i CTRL', $pl$
Menedżer okien może używać klawiszy ALT i CTRL do własnych skrótów, na przykład do przesuwania okien. Zmień lub wyłącz te skróty w ustawieniach pulpitu albo wybierz inne w kliencie.

Gdy nie działają znaki specjalne, sprawdź układ klawiatury i metodę wprowadzania w systemie. Jeśli działają w innych programach, a w kliencie nie, [zgłoś błąd](/pl/support/report-a-bug), podając dystrybucję i pulpit.
$pl$),
    ('faq-client-controls', 'Can I change the mouse and keyboard controls?', $en$
Yes. Open the preferences in the client. You can change how the mouse buttons work, assign keys to actions, spells and items, and use the arrow keys to walk.

If the controls feel wrong after an update, look at the same place first. Settings are kept on your computer, so another computer has its own.
$en$, 'Czy mogę zmienić sterowanie myszą i klawiaturą?', $pl$
Tak. Otwórz ustawienia w kliencie. Możesz zmienić działanie przycisków myszy, przypisać klawisze do akcji, zaklęć i przedmiotów oraz chodzić strzałkami.

Jeśli po aktualizacji sterowanie działa inaczej, zajrzyj najpierw tam. Ustawienia są zapisane na komputerze, więc każdy komputer ma własne.
$pl$),
    ('faq-client-mac', 'How do I install the client on a Mac?', $en$
Download the package for macOS from the [download page](/en/download), choose the version for your processor (Apple or Intel), open it and move Oteryn to the Applications folder.

If there is no macOS package on the page, it is not available at the moment. If the system blocks the first start, open the privacy and security settings of the Mac and allow Oteryn there, but only for a file from our page.
$en$, 'Jak zainstalować klienta na Macu?', $pl$
Pobierz pakiet dla macOS ze [strony pobierania](/pl/download), wybierz wersję dla swojego procesora (Apple lub Intel), otwórz ją i przenieś Oteryn do folderu Aplikacje.

Jeśli na stronie nie ma pakietu dla macOS, w tej chwili jest niedostępny. Gdy system zablokuje pierwsze uruchomienie, otwórz ustawienia prywatności i ochrony Maca i tam zezwól na Oteryn, ale tylko dla pliku z naszej strony.
$pl$),
    ('faq-rules-report-name', 'How do I report an offensive character or guild name?', $en$
Open [Reports](/en/support/reports), choose a player or a guild and pick the category for the name. Write the name exactly as it appears and say why it breaks the [rules](/en/rules). If it is in another language, explain what it means.

In the client you can do the same with Ctrl+Alt+R. A name that you just do not like is not a violation.
$en$, 'Jak zgłosić obraźliwe imię postaci lub nazwę gildii?', $pl$
Otwórz [Zgłoszenia](/pl/support/reports), wybierz gracza lub gildię i kategorię dotyczącą nazwy. Przepisz nazwę dokładnie i napisz, dlaczego łamie [zasady](/pl/rules). Jeśli jest w innym języku, wyjaśnij jej znaczenie.

W kliencie zrobisz to skrótem Ctrl+Alt+R. Imię, które po prostu Ci się nie podoba, nie jest naruszeniem.
$pl$),
    ('faq-rules-report-statement', 'How do I report something that a player said in the game?', $en$
In the client press Ctrl+Alt+R and choose a statement. Select the exact words, the reason and, if needed, add a translation. Report it soon, because older chat may no longer be available.

You can also use [Reports](/en/support/reports) and quote the words with the world and the time. Do not answer in the same tone, because your own words can be reported too. You can ignore a player in the chat.
$en$, 'Jak zgłosić wypowiedź gracza w grze?', $pl$
W kliencie naciśnij Ctrl+Alt+R i wybierz wypowiedź. Zaznacz dokładne słowa i powód, a w razie potrzeby dodaj tłumaczenie. Zrób to szybko, bo starszy czat może być już niedostępny.

Możesz też użyć [Zgłoszeń](/pl/support/reports) i zacytować słowa, podając świat i godzinę. Nie odpowiadaj tym samym tonem, bo Twoje słowa też można zgłosić. Gracza możesz ignorować na czacie.
$pl$),
    ('faq-rules-report-content', 'How do I report a post, a comment, a signature or a guild description?', $en$
Open [Reports](/en/support/reports) and choose content, or a guild if it is about the guild description. Paste the address of the page and quote the part that breaks the [rules](/en/rules).

This also covers character comments, books and letters in the game. For those, tell us where you saw the text. One report is enough, even if many players saw it.
$en$, 'Jak zgłosić wpis, komentarz, podpis lub opis gildii?', $pl$
Otwórz [Zgłoszenia](/pl/support/reports) i wybierz treść albo gildię, jeśli chodzi o jej opis. Wklej adres strony i zacytuj fragment, który łamie [zasady](/pl/rules).

Dotyczy to też komentarzy postaci oraz książek i listów w grze. Wtedy podaj, gdzie widać tekst. Wystarczy jedno zgłoszenie, nawet jeśli widziało to wielu graczy.
$pl$),
    ('faq-rules-name-lock', 'My character name was rejected as against the rules', $en$
If a name breaks the [rules](/en/rules), you have to change it before you can play that character again. Your [sanction history](/en/account/sanctions) explains the decision and what to do next.

Choose a name that follows the [naming rules](/en/faq/character-create). If you think the decision is wrong, appeal in the same place before you pick a new name.
$en$, 'Imię mojej postaci uznano za niezgodne z zasadami', $pl$
Jeśli imię łamie [zasady](/pl/rules), trzeba je zmienić, zanim znów zagrasz tą postacią. [Historia sankcji](/pl/account/sanctions) wyjaśnia decyzję i dalsze kroki.

Wybierz imię zgodne z [zasadami nazw](/pl/faq/character-create). Jeśli uważasz decyzję za błędną, odwołaj się w tym samym miejscu, zanim wybierzesz nowe.
$pl$),
    ('faq-rules-acknowledged', 'Can I appeal after I have accepted a punishment?', $en$
Confirming that you have read a decision does not mean that you agree with it. If the sanction still offers an appeal in your [sanction history](/en/account/sanctions), you can send one.

Each decision is checked once more by a member of staff. After that the answer is final. Tickets and forum posts about the same case do not speed it up.
$en$, 'Czy mogę odwołać się po zaakceptowaniu kary?', $pl$
Potwierdzenie, że decyzja została przeczytana, nie oznacza zgody z nią. Jeśli przy karze w [historii sankcji](/pl/account/sanctions) jest nadal możliwość odwołania, możesz je wysłać.

Każdą decyzję ponownie sprawdza członek obsługi. Potem odpowiedź jest ostateczna. Zgłoszenia i wpisy na forum w tej samej sprawie niczego nie przyspieszą.
$pl$),
    ('faq-rules-record', 'What is my violation record?', $en$
It is the list of warnings and punishments of your account. You find it in your [sanction history](/en/account/sanctions), and only you and our staff can see it. Each entry shows the reason, the date and how long it lasts.

Earlier violations count when we decide about a new one, so repeated cases lead to longer punishments. We do not use points or levels of conduct.
$en$, 'Czym jest moja historia naruszeń?', $pl$
To lista ostrzeżeń i kar na Twoim koncie. Znajdziesz ją w [historii sankcji](/pl/account/sanctions) i widzisz ją tylko Ty oraz nasza obsługa. Każdy wpis pokazuje powód, datę i czas trwania.

Wcześniejsze naruszenia mają znaczenie przy nowych decyzjach, więc powtarzanie ich prowadzi do dłuższych kar. Nie używamy punktów ani poziomów zachowania.
$pl$),
    ('faq-rules-categories', 'Which kinds of rule violations are there?', $en$
- **Names:** offensive or misleading names of characters and guilds.
- **Words:** insults, threats, spam and illegal content in chats, on the forum or in profiles.
- **Cheating:** bots, changed clients and the use of errors.
- **Fraud:** false staff members, stolen accounts and trade with accounts or coins outside our service.
- **Disruption:** attacks on the service and false reports.

The [community rules](/en/rules) are the full and binding version.
$en$, 'Jakie są rodzaje naruszeń zasad?', $pl$
- **Nazwy:** obraźliwe lub wprowadzające w błąd imiona postaci i nazwy gildii.
- **Słowa:** obelgi, groźby, spam i nielegalne treści na czacie, forum lub w profilach.
- **Oszukiwanie w grze:** boty, zmienione klienty i wykorzystywanie błędów.
- **Wyłudzenia:** podszywanie się pod obsługę, kradzież kont oraz handel kontami lub coinami poza naszym serwisem.
- **Zakłócanie:** ataki na serwis i fałszywe zgłoszenia.

Pełną i wiążącą wersją są [zasady społeczności](/pl/rules).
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
