# DiskAcre — skaner i aplikacja GPUI

Opis techniczny po polsku. Krótki opis po angielsku: [README](../README.md).

Narzędzie na Windows 11 x64 w Rust: skaner metadanych drzewa katalogów (CLI) oraz okno analizatora w GPUI (`--features gui`). Miara domyślna to logiczne bajty strumienia pliku; hardlinki są liczone osobno, a niedostępne dane są jawną luką, nigdy zerem. Skan nie odczytuje treści plików (robi to tylko wyszukiwanie duplikatów uruchamiane przez użytkownika), nie schodzi przez katalogowe punkty reparse i nie pobiera placeholderów.

## Budowa

```powershell
cargo build --release --locked                      # CLI (--golden działa też tutaj)
cargo build --release --locked --features gui       # CLI + okno GPUI (--gui, --smoke)
```

Build z `gui` tworzy dwa pliki: `diskacre.exe` (konsola i okno) oraz `diskacre-gui.exe` (samo okno, bez konsoli).

Przypięte zależności: `gpui` i `gpui_platform` w wersji `0.3.0`, target MSVC.

## Aplikacja (okno GPUI)

```powershell
.\target\release\diskacre.exe --gui --workers 4 'D:\Dane'   # ścieżkę można pominąć: --gui
```

W buildzie z `gui` uruchomienie exe **bez żadnych argumentów** (np. dwuklik) od razu otwiera okno aplikacji — własna konsola jest wtedy ukrywana, jeśli proces jest jedynym w konsoli (gdy uruchamiasz z terminala, terminal zostaje). Buildy są linkowane ze **statycznym CRT** (`.cargo/config.toml`: `-C target-feature=+crt-static`), więc nie wymagają `VCRUNTIME140.dll` ani VC++ Redistributable — zależą tylko od systemowych DLL Windows 11.

Ścieżka z CLI jest tylko wpisana w polu „Źródło" — skan zaczyna jawna akcja (`Skanuj` albo Enter w polu źródła). Bez `--workers` skan używa największej potęgi dwójki nieprzekraczającej 80% rdzeni logicznych (system dostaje co najmniej 1/5 rdzeni wolnych): np. 20 rdzeni → 16 workerów, 16 → 8, 8 → 4, 4 → 2. Jawne `--workers N` nadpisuje tę politykę. Okno ma ciemny motyw, domyślnie drzewo oraz listę z mapą i osadzone fonty **IBM Plex Sans** i **JetBrains Mono NL** (`assets/fonts`, SIL OFL 1.1). Elementy okna:

- **Strona startowa** — karty dysków z wolnym miejscem i przyciskami `Skanuj` oraz `Skan MFT` (gdy program działa jako administrator), `Wybierz folder…` (**Ctrl+O**), `Wszystkie dyski`, `Otwórz zapisany skan…`, ulubione i ostatnie skany. Folder można też przeciągnąć do okna. Po skanie to samo pole źródła otwiera przycisk `Dyski`.
- **Nawigacja** — strzałki wstecz, dalej i w górę, `Dyski`, klikalna ścieżka, `Odśwież` lub `Anuluj`, `Filtr` i jeden przełącznik widoków: `Lista`, `Obie`, `Mapa`, `Typy`, `Analiza`, `Zmiany`. W wąskim oknie `Odśwież` i gwiazdka są tylko w menu „⋯”. Pasek stanu pokazuje wolne miejsce na dysku otwartego folderu.
- **Filtry** — pola są widoczne podczas edycji oraz przy aktywnych kryteriach lub błędzie. Nazwa (fragment lub maska, bez względu na wielkość liter), lista rozszerzeń (pliki), minimalny rozmiar (≥). Kryteria tekstowe są łączone OR, próg działa AND. Błędny próg pokazuje błąd i zostawia poprzedni filtr. Wpisy o nieznanym rozmiarze przy progu trafiają do „nierozstrzygniętych", nigdy jako 0 B. Podsumowanie pokazuje sumę dopasowań i sumę bazową.
- **Lista** — dzieci bieżącego folderu (znane rozmiary malejąco, potem nierozstrzygnięte), zaznaczenie znacznikiem `▸ `; pliki z rozszerzeniem mają kolorowy **badge rozszerzenia** (kolor kategorii jak na mapie; foldery i pliki bez rozszerzenia mają ikonę). Pojedynczy klik wybiera; **podwójny klik na katalogu (albo Enter) wchodzi do katalogu, podwójny klik na pliku otwiera plik w domyślnej aplikacji systemowej** (`ShellExecuteW` „open").
- **Mapa** — deterministyczny squarified treemap z **zagnieżdżonymi kaflami** (jak w SpaceSniffer, z umiarem): domyślnie widać do **5 poziomów**. Przyciski `−` i `+` w nagłówku mapy lub skróty `Ctrl+-` i `Ctrl++` zmieniają limit od 1 do 8 bez ponownego skanowania. Małe kafle pozostają niepodzielone. Podział odbywa się automatycznie, z progami malejącymi z głębokością (108×70 → 86×56 → 59×39 px) i adaptacyjnym paskiem nagłówka/marginesem rosnącymi z rozmiarem kafla (14–34 px / 3–8 px); duży kafel z jednym dzieckiem (≥ 12 000 px²) też jest dzielony, żeby nie zostawał pusty kafel. Na poziomie 0 własne kafle dostaje maks. 719 pozycji + `Pozostałe` (razem do 720; członkowie dostępni przez listę), z jednego katalogu branych jest najwyżej 320 największych dzieci; łączny budżet to `TILE_TARGET = 2000` kafli (hipoteza do pomiaru) z rezerwą na zagnieżdżenia. Otwarte foldery są ciemnymi ramkami, zamknięte mają kolor folderów, a pliki kolor swojej kategorii. Kreskowany kafel `Pozostałe` otwiera listę. Złoty obrys wskazuje zaznaczenie. Pasek stanu pokazuje nazwę i rozmiar kafla pod kursorem. **Etykiety** zależą od dostępnego miejsca. Pliki i foldery bez widocznych dzieci pokazują rozmiar w drugim wierszu, jeśli jest miejsce. Rozwinięte foldery mają rozmiar w nagłówku. Na szerokich kaflach pierwszego poziomu widać też procent znanych bajtów dopasowanych przez filtr. Wybierane są maksymalnie 256 etykiet (zawsze ze zaznaczonym), a kafle < 1,5 px i ramki (mniejszy wymiar < 6 px) są pomijane w malowaniu (zaznaczony kafel jest malowany zawsze). Kliknięcie kafla zaznacza go (najgłębszy kafel pod punktem — można zaznaczyć wnuka i otworzyć go Enterem), **dwuklik na kaflu folderu wchodzi do tego folderu** (także zagnieżdżonego), a **dwuklik na kaflu pliku otwiera plik** w domyślnej aplikacji; klik w pasek nagłówka kafla wybiera sam katalog. Mapa jest malowana jednym `canvas` z `paint_quad`; baza `MapBase` (geometria, kolory, kandydaci etykiet, „Pozostałe”) jest liczona raz na klucz układu i limit poziomów, a zmiana zaznaczenia lub hover tylko wybiera indeks kafla i podzbiór etykiet (bez ponownego `tile_kind`/`format!`), listę i panel pominięć wirtualizuje `uniform_list`. Układ jest wersjonowany kluczem (generacja, przypięta rewizja danych, folder, rewizja filtra, rozmiar i skala widoku) — nieaktualny układ nie przyjmuje kliknięć i jest zastępowany komunikatem `Aktualizowanie mapy…`.
- **Szczegóły** — ten sam układ dla każdego pliku i folderu, także obok raportów: nazwa, ścieżka, rozmiar z udziałem w folderze, a potem sekcje **Miejsce**, **Daty** i **Atrybuty**. Identyfikatory i liczby bitowe są w zwiniętej sekcji **Dane techniczne**. Na dole zawsze są te same cztery przyciski: `Otwórz`, `Eksplorator`, `Kopiuj ścieżkę`, `Do Kosza…`. Panel pominięć i pasek stanu z czasem skanu działają jak dotąd.

Podczas skanu widok (mapa, lista, liczniki) jest odświeżany z przypiętej rewizji danych co ~150 ms (pasek `Czas:` co ~100 ms). Lista i mapa folderu, który ma pod sobą ponad 4096 wpisów, powstają w osobnym wątku. Okno czeka na nie najwyżej 4 ms, a potem rysuje poprzedni stan i podmienia go, gdy nowy jest gotowy. Folder otwierany pierwszy raz pokazuje w tym czasie „Wczytywanie listy…”. Mniejsze foldery odświeżają się od razu. Wątek okna i wątek dołączający wyniki do drzewa mają priorytet o stopień wyższy od wątków skanu, więc okno nie czeka na procesor zajęty skanem.

Klawiatura: `Tab`/`Shift+Tab` przełącza fokus (źródło → filtry → wyniki → szczegóły → pominięcia), `Enter` uruchamia skan / otwiera zaznaczony folder albo plik w domyślnej aplikacji / zatwierdza filtr, strzałki góra/dół poruszają się po liście, `Alt+Lewo`/`Alt+Prawo` to historia, `Alt+Góra` wchodzi do rodzica, `Esc` zamyka panel albo wraca fokusem do wyników. Pisanie trafia do aktywnego pola. Stany (fokus, zaznaczenie, wyłączony przycisk) mają znaczniki tekstowe i role/etykiety dostępności; ręczna sesja Narratora nie została jeszcze wykonana.

### Wyszukiwanie i ulubione

- **Ctrl+F** otwiera pola filtrów. **Ctrl+V** zastępuje zawartość aktywnego pola pierwszym wierszem ze schowka. Działa też w polu ścieżki źródłowej.
- Wpisz fragment nazwy lub maskę całej nazwy. W masce `*` oznacza dowolny ciąg znaków, a `?` jeden znak. Przykładowa maska `kopia-??.zip` pasuje do `kopia-01.zip`. Rozszerzenia oddzielaj przecinkiem, średnikiem lub spacją, np. `mp4, mkv, mov`. Nazwa i dozwolone rozszerzenia to warunki alternatywne. W polu **Rozszerzenie** wpisz `!tmp,!bak`, aby pominąć te pliki nawet wtedy, gdy pasują do nazwy. Wykluczenia dotyczą tylko plików.
- **Rozmiar** ogranicza oba warunki. Wpisz `500 MiB` dla minimum, `..10 MB` dla maksimum, `1 MiB..1 GiB` dla przedziału z oboma końcami włącznie albo `=0` dla dokładnie zera bajtów. Każda granica przyjmuje całkowitą liczbę bajtów lub liczbę z jednostką od KB do TB albo od KiB do TiB. Wpisy o nieznanym rozmiarze pozostają nierozstrzygnięte przy aktywnym ograniczeniu rozmiaru.
- Po zakończeniu skanu **Ctrl+Enter** uruchamia wyszukiwanie w bieżącym folderze i wszystkich podfolderach. Podsumowanie obejmuje wszystkie pasujące pliki o znanym rozmiarze. Lista i CSV zawierają do 250 największych. Wybierz **Zmień filtry**, aby poprawić zapytanie. **Esc** zamyka wyniki. Przejście do pliku czyści filtr listy.
- Pole daty ogranicza wyniki do ostatniej doby, 7 lub 30 dni albo roku, lub do plików starszych niż 3 miesiące, pół roku, rok, 2 lub 5 lat. Dla folderu liczy się najnowszy plik w gałęzi. Wpisy bez znanej daty nie pasują.
- W raportach i wynikach kliknięcie zaznacza pozycję i pokazuje jej szczegóły, **podwójne kliknięcie** przechodzi do niej na liście, a prawy przycisk otwiera menu. Wiersze pokazują najpierw nazwę, dalej folder nadrzędny. CSV zachowuje pełne ścieżki.
- Gwiazdka obok ścieżki lub **Ctrl+D** dodaje bieżący folder do ulubionych albo go usuwa. **Alt+1** do **Alt+9** otwiera pierwszych dziewięć ulubionych. Ulubione są zapamiętywane między uruchomieniami.
- Kliknięcie kategorii w legendzie mapy wyróżnia widoczne kafelki tej kategorii bez zmiany ich położenia. Ponowne kliknięcie przywraca pełne kolory. Wyróżnienie nie zmienia sum ani filtrów.

### Porównanie skanów

Po skanie otwórz **Zmiany** (**Ctrl+G**) i wybierz **Zapisz migawkę**. Odśwież skan i otwórz ten sam folder, a następnie ponownie wybierz **Zmiany**. Każdy tryb i folder ma osobną migawkę, zapisaną w `%APPDATA%\DiskAcre\snapshots` do jej zastąpienia lub usunięcia. Przełączanie trybu zachowuje obie migawki. Żadna z nich nie przechowuje poprzedniego drzewa.

Porównanie obejmuje cały wybrany folder, niezależnie od filtrów wyszukiwania. W obu trybach pliki leżące bezpośrednio w wybranym folderze tworzą osobny wiersz.

- **Podfoldery** to tryb domyślny. Pokazuje sumy rozmiarów logicznych i liczbę plików w każdym bezpośrednim podfolderze razem z jego zawartością.
- **Wszystkie poziomy** pokazuje względne ścieżki podfolderów i liczy w każdym wyłącznie jego własne pliki. Dzięki temu widać, gdzie przybyło i ubyło danych, nawet gdy łączny rozmiar folderu nadrzędnego się nie zmienił. Każdy wpis trafia do jednej sumy.

Filtry rozdzielają wzrost, spadek, pozycje widoczne tylko teraz lub tylko wcześniej oraz zmiany liczby plików przy stałym rozmiarze. Pasek podsumowuje wzrost, spadek i bilans **widocznych wierszy**. Karty u góry dotyczą całego folderu. Nagłówki **Zmiana** i **Pliki** porządkują wyniki według wartości bezwzględnej zmiany. **Ctrl+C** kopiuje widoczne zestawienie do schowka jako CSV. Kliknięcie istniejącego podfolderu otwiera go w analizatorze.

Dopasowanie odbywa się po nazwie. Zmiana nazwy może więc dać dwie pozycje. Porównanie nie rozpoznaje zmian zawartości o identycznych sumach. Przy wyniku częściowym brak pozycji nie potwierdza usunięcia. Tryb podfolderów mieści 8192 bezpośrednie podfoldery i 1 048 576 jednostek UTF-16 ich nazw. Tryb wszystkich poziomów mieści 65 536 podfolderów i 4 194 304 jednostki UTF-16 ich ścieżek względnych. Po przekroczeniu któregoś limitu pozostają tylko sumy całego folderu.

Tryb podfolderów przegląda bezpośrednie dzieci w porcjach po 2048 wpisów. Tryb wszystkich poziomów przechodzi drzewo w pamięci w tle, zwalniając blokadę co 4096 kroków. Zamknięcie raportu anuluje pracę. Migawki nie wymagają ponownego odczytu metadanych z dysku. Syntetyczny pomiar bez uruchamiania okna można powtórzyć poleceniem `cargo test --locked --release --features gui --bin diskacre -- changes::tests::measure_twenty_million --ignored --nocapture`. Test buduje 160 grup po 250 podfolderów z 500 wpisami w każdym. Czas budowy drzewa nie wchodzi do czasów migawki, porównania i analizy.

### Możliwe duplikaty

**Analiza → Te same nazwy** grupuje pliki w bieżącym folderze i podfolderach według identycznej nazwy (łącznie z wielkością liter) i rozmiaru logicznego. Domyślne minimum to 1 MiB. Można je zmienić na 1 B, 100 MiB albo 1 GiB. Analiza korzysta z ostatniego skanu i pomija filtry listy, wpisy bez rozmiaru i pliki puste. **Esc** zamyka widok i anuluje pracę w tle.

**Zgodna nazwa i rozmiar nie potwierdzają identycznej zawartości.** Ta analiza nie otwiera plików. Zawartość porównują **Duplikaty** (**Ctrl+J**). Suma obejmuje wszystkie wpisy w grupie, w tym możliwe dowiązania twarde. Nie należy traktować jej jako ilości miejsca do odzyskania. Pliki o zmienionych nazwach trafiają do różnych grup.

Podsumowanie uwzględnia wszystkie grupy z co najmniej dwoma wpisami. Lista i CSV zawierają do 250 grup o największym łącznym rozmiarze. Kliknięcie grupy pokazuje do 250 ścieżek. Można je zaznaczać i kopiować. **Wróć** przywraca zestawienie grup.

Indeks działa tylko na żądanie. Pierwsze grupy mieszczą się w tablicy o 65 536 pozycjach. Pozostałe wpisy trafiają do 256 części po 8 bajtów na wpis przed uwzględnieniem zapasu pojemności. Po sortowaniu kod sprawdza zgodność nazw UTF-16 i rozmiarów w drzewie. Pomiar na dwóch syntetycznych drzewach po 20 mln plików uruchamia polecenie `cargo test --locked --release --features gui --bin diskacre -- analysis::copies::tests::measure_candidates --ignored --nocapture`. Test obejmuje grupowanie w RAM po zbudowaniu drzewa.

### Sortowanie listy

Kliknij **Nazwa**, **Pliki** lub **Rozmiar**, aby zmienić kolejność wyników. Kolejne kliknięcie odwraca kierunek. Przy sortowaniu według rozmiaru pozycje o nieznanym rozmiarze pozostają na końcu. **Pliki** obejmuje całą gałąź folderu. **Udział** pokazuje procent sumy znanych rozmiarów po zastosowaniu filtrów. Kreska oznacza brak podstaw do obliczenia udziału.

### Typy plików

**Typy** (**Ctrl+4**) pokazują, ile miejsca zajmuje każdy typ pliku w bieżącym folderze i podfolderach: PNG, JPG, MP4, ZIP i tak dalej, zebrane w kategorie. Kategorie można zwijać, a tabelę ułożyć według rozmiaru lub liczby plików. Kliknięcie typu pokazuje obok do 250 jego największych plików. **Wybierz pliki…** otwiera je na liście z zaznaczaniem, a **Pokaż na mapie** wyróżnia je na mapie. Zestawienie można skopiować jako CSV.

### Analiza folderu

Po skanie kliknij **Analiza** lub naciśnij **Ctrl+I**. Raport obejmuje bieżący folder z podfolderami, niezależnie od filtrów listy. Raporty wybiera się z listy po lewej (w wąskim oknie z menu **Raporty**). Klawisze **1–9** otwierają największe pliki, największe foldery, typy plików, przedziały rozmiarów, atrybuty Windows, puste foldery, foldery z największą liczbą plików w całej gałęzi, najdłuższe ścieżki i znów typy plików. **Esc** zamyka raport. Kliknięcie nagłówka sortuje widoczne zestawienie. **Ctrl+C** kopiuje je jako CSV z rozmiarem w bajtach. W zwykłym widoku wyników ten skrót kopiuje ścieżkę zaznaczenia.

Kategorie wynikają z rozszerzeń i mają te same kolory co na mapie. Po skanie **Ctrl + kliknięcie** typu pliku w legendzie mapy otwiera listę jego największych plików dla całej bieżącej gałęzi.

Raport **Najdłuższe ścieżki** pokazuje do 250 najdłuższych ścieżek plików o znanym rozmiarze. Długość obejmuje ścieżkę od podstawy skanu wraz z separatorami, w jednostkach UTF-16. W CSV kolumna długości zastępuje liczbę plików.

**Gotowe wyszukiwania** znajdują puste pliki, pliki od 1 B do 4 KiB oraz pliki od 1 GiB, a także pliki tymczasowe, logi, zrzuty pamięci, kopie zapasowe, instalatory, obrazy dysków, archiwa i wideo według rozszerzeń. Raport **Rozmiary** pokazuje rozkład według bajtów albo liczby plików. Kliknięcie segmentu otwiera pasujące pliki.

Na liście plików i pustych folderów pole wyboru lub **Ctrl + kliknięcie** zaznacza lub odznacza pozycję. **Ctrl+A** wybiera całą listę wyników (do 250 pozycji). Przyciski **10**, **50** i **100** wybierają największe pliki niezależnie od kolejności wyświetlania. Pojawiają się, gdy lista zawiera więcej pozycji niż dany próg. Pasek zaznaczenia pokazuje łączny rozmiar, udział w bajtach całego wyniku o znanym rozmiarze i pozwala skopiować ścieżki. Przy aktywnym zaznaczeniu **Ctrl+C** kopiuje tylko zaznaczone wiersze CSV. Zmiana sortowania zachowuje zaznaczenie, a zmiana zakładki je czyści.

### Gdzie znajdują się pasujące pliki

Po wyszukaniu w podfolderach lub otwarciu grupy wyników wybierz **1 Pliki**, **2 Foldery wg rozmiaru** albo **7 Foldery wg liczby plików**. Te same cyfry działają jako skróty. Rankingi obejmują odpowiednio do 250 największych plików, do 250 folderów z największą sumą bajtów i do 250 folderów z największą liczbą dopasowań. Licznik folderów uwzględnia wszystkie lokalizacje, również poza rankingiem.

Każdy folder obejmuje wyłącznie pasujące pliki znajdujące się bezpośrednio w nim. Pliki z podfolderów trafiają do osobnych wierszy. Udział procentowy odnosi się do bajtów w widoku **2** i liczby plików w widoku **7**, zawsze względem całej grupy. **Ctrl+C** kopiuje bieżący ranking jako CSV. Przełączenie widoku czyści zaznaczenie plików. Oba rankingi powstają podczas wyszukiwania, więc przełączanie widoków nie wymaga kolejnego przeglądania drzewa.

Kliknięcie rozszerzenia, przedziału lub atrybutu wyświetla do 250 największych pasujących plików. **Wróć** przywraca zestawienie. Przejście do wyniku czyści aktywne filtry listy.

Obliczenia korzystają z drzewa w pamięci, w tle i na żądanie. Zamknięcie raportu przerywa obliczenia. Rankingi obejmują do 250 pozycji, a lista pustych folderów pokazuje pierwsze 250 znalezionych. Po 4096 różnych rozszerzeniach nowe typy trafiają do zbiorczej pozycji bez podglądu plików. Rozmiary są logiczne. Pliki bez znanego rozmiaru mają osobny licznik. Atrybuty mogą się nakładać i zależą od danych zwróconych przez skaner. Foldery w rankingu mogą zawierać inne foldery z tego samego zestawienia.

## Układ okna i nowe narzędzia

- **Panele.** Drzewo folderów (**Ctrl+B**), środek w trzech trybach (**Ctrl+1** lista, **Ctrl+2** lista i mapa, **Ctrl+3** mapa) oraz szczegóły (**Ctrl+P**). Podziały między panelami można przeciągać, a podwójne kliknięcie przywraca domyślną szerokość. W trakcie przeciągania widać linię, a panele i mapa przeliczają się raz, po puszczeniu przycisku. W wąskim oknie najpierw znikają panele boczne.
- **Drzewo** pokazuje podfoldery od największego, z udziałem w folderze nadrzędnym. Podąża za bieżącym folderem. Rozwinięte gałęzie są liczone tylko po zmianie danych.
- **Zaznaczenie jest wspólne.** Kliknięcie zagnieżdżonego kafla obrysowuje na liście wiersz folderu, w którym leży plik.
- **Kolumny listy:** typ, rozmiar, na dysku, udział, pliki, data modyfikacji. Prawy przycisk na nagłówku włącza i wyłącza kolumny. Dla folderu data oznacza najnowszy plik w gałęzi. Przy braku miejsca kolumny znikają przed skróceniem nazwy.
- **Wielokrotne zaznaczenie:** Ctrl + klik, Shift + klik, Shift + strzałki, **Ctrl+A** (do 100 000 pozycji).
- **Menu kontekstowe** na liście, mapie, w drzewie i raportach: otwieranie, Eksplorator, kopiowanie ścieżek, nazw i ścieżek z rozmiarami, terminal w folderze, zmiana nazwy, odświeżenie folderu, ulubione, wyróżnienie lub filtr po rozszerzeniu, Kosz, właściwości systemowe.
- **Kosz.** Usuwanie zawsze przechodzi przez okno potwierdzenia z listą ścieżek i sumą. Enter niczego nie zatwierdza. Program nie ma trwałego usuwania. Odmawia usunięcia korzenia dysku, folderu Windows, zawartości System32, SysWOW64, WinSxS i kilku podobnych folderów, Program Files, ProgramData, profilu użytkownika i folderów, które je zawierają. Odrzuca też nazwy, które powłoka Windows odczytałaby inaczej (z `*`, `?`, końcową kropką lub spacją). Ostrzega przy plikach systemowych i przy zaznaczeniu wszystkich kopii. Po operacji z wyniku znikają tylko wpisy, których naprawdę nie ma na dysku.
- **Puste foldery** można zaznaczyć w raporcie i przenieść do Kosza razem. Tuż przed operacją program sprawdza na dysku, czy nadal są puste, i pomija pozostałe.
- **Zmiana nazwy (F2)** działa na jednej pozycji i nigdy nie zastępuje istniejącego pliku. Chronione foldery są odrzucane tak samo jak przy Koszu.
- **Zapisane skany.** **Ctrl+S** zapisuje wynik do pliku `.adskan`, a **Otwórz zapisany skan…** pokazuje go bez czytania dysku. Pasek stanu podaje datę skanu, a okno Kosza przypomina, że zawartość mogła się od tego czasu zmienić.
- **F5** odświeża tylko bieżący folder i podmienia go w wyniku. **Ctrl+F5** skanuje wszystko od nowa. Podmienione rekordy zajmują pamięć do następnego pełnego skanu, a ich liczbę pokazuje Diagnostyka.
- **Ulubione, historia i ustawienia** są zapisywane w `%APPDATA%\DiskAcre\settings.json`. Folder starszych wersji (`%APPDATA%\AnalizatorDysku`) zmienia nazwę przy pierwszym uruchomieniu. Zmienna `DISK_SETTINGS_DIR` wskazuje inny folder. Ulubiony folder spoza bieżącego wyniku uruchamia skan. Historia mieści 200 skanów i pokazuje zmianę rozmiaru względem poprzedniego pełnego skanu tej samej lokalizacji.
- **Język.** Angielski, francuski, niemiecki, włoski, polski, rosyjski i chiński uproszczony. Na początku program bierze pierwszy język z ustawień Windows, do którego ma tłumaczenie, a gdy żadnego nie ma, angielski. Zmiana w Ustawieniach działa od razu i jest zapamiętywana. Od języka zależą też znak dziesiętny, odstępy w liczbach, nagłówki CSV i raport HTML. Komunikaty wiersza poleceń są tylko po angielsku.
- **Filtry** można zapisać i wybrać z menu „Zapisane".
- **Mapa** może używać rozmiaru logicznego albo miejsca zajętego na dysku (menu „Widok"). Opcjonalnie pokazuje liczbę plików na folderach. Kolory kategorii zmienia się w Ustawieniach.
- **Raporty:** doszły **Wiek**, **Do sprawdzenia** (pliki tymczasowe, zrzuty, dzienniki, kopie, stare instalatory, duże i dawno niezmieniane, puste) oraz **Dowiązania** z rodzajem i celem.
- **Duplikaty (Ctrl+J)** porównują zawartość: najpierw rozmiary z drzewa, potem po 16 KiB z początku i końca pliku, na końcu SHA-256 całości. Nazwy nie mają znaczenia. Twarde dowiązania do jednego pliku nie są liczone jako miejsce do odzyskania. Pliki w chmurze są pomijane, żeby nic nie pobierać. „Zaznacz nadmiarowe" zostawia najstarszy plik w grupie. Porównanie obejmuje najwyżej 2 mln największych kandydatów. Początki i końce czyta do 16 wątków, a całe pliki najwyżej 4.
- **Eksport** (menu „⋯"): cała gałąź do CSV lub JSON raport folderu w HTML oraz widoczna mapa jako obraz SVG. Plik docelowy powstaje dopiero po pełnym zapisie. Eksport można anulować na pasku stanu.
- **Skróty do Windows** (menu „⋯"): systemowe Czyszczenie dysku i lista zainstalowanych aplikacji. Program tylko otwiera te ekrany Ustawień.
- **Diagnostyka** (menu „⋯"): pamięć procesu, czas i szybkość skanu, rozmiar rekordów i nazw, czas ostatniego układu mapy.

### Czas i rozmiar fizyczny plików

Oba skanery zapisują datę modyfikacji i przydział każdego pliku. Rekord nadal ma 32 bajty: data zajmuje pole, którego pliki nie używały, a przydział jest kodowany w czterech wolnych bitach jako zaokrąglenie rozmiaru. Tylko nietypowe pliki (skompresowane, częściowo rzadkie, z zapasem) trafiają do osobnej tablicy po 16 bajtów. Suma „na dysku" liczy każde twarde dowiązanie osobno. Kreska oznacza, że część plików nie miała danych o przydziale.

Zapis daty i przydziału kosztował początkowo około 5% czasu skanu. Późniejsza przebudowa skanera odzyskała to z nadwyżką, zob. [Benchmark](#benchmark).

### Testy widoków bez okna

`cargo test --locked --features gui-test --bin diskacre` renderuje wszystkie panele, raporty i okna dialogowe w pamięci. Test nie otwiera okna i nie używa wskaźnika. Pomijany domyślnie test `capture_views` zapisuje prawdziwe obrazy wszystkich widoków z okna na drugim monitorze, a przy jednym monitorze poza pulpitem (zmienna `DISK_SHOT_LANG` wybiera język, pozostałe zmienne: `DISK_SHOT_ROOT` i `DISK_SHOT_DIR`).

Czas pojedynczych klatek mierzy pomijany domyślnie test `measure_frames`. Skanuje wskazany folder trzy razy, a potem dodaje do wyniku w pamięci folder z milionem plików. `busy` to najdłuższe zajęcie wątku okna, `ready` to czas do gotowego widoku.

```powershell
$env:DISK_VIEW_ROOT = 'C:\'
cargo test --locked --release --features gui-test --bin diskacre -- measure_frames --ignored --nocapture
```

## CLI skanera

```powershell
.\target\release\diskacre.exe 'C:\Dane'                 # domyślna polityka workerów
.\target\release\diskacre.exe --workers 4 'C:\Dane'
```

Bez `--workers` skaner bierze największą potęgę dwójki ≤ 80% rdzeni logicznych (`available_parallelism()`), zostawiając systemowi co najmniej 1/5 rdzeni (np. 20 rdzeni → 16, 16 → 8, 8 → 4, 4 → 2). `--workers N` (1..=256) nadpisuje politykę (tryby `--profile`/`--profile-cancel` walidują 1..=64, domyślnie 4). Wynik to jeden rekord JSON z liczbą plików, katalogów (włącznie z korzeniem), logicznymi bajtami, lukami i pomiarami czasu. `elapsed_ms` obejmuje otwarcie korzenia, start i domknięcie workerów oraz skan; `first_file_ms` to czas do pierwszego zarejestrowanego pliku (`null` dla pustego drzewa); `queries` zlicza pobrania partii katalogowych, w tym wywołania kończące enumerację.

Jeden worker wykonuje iteracyjny DFS; przy większej puli osobne wątki I/O przejmują dostępne poddrzewa, a katalogi są otwierane względem uchwytów rodziców wewnątrz skanu. Po Ctrl+C skaner przerywa przydzielanie pracy i kończy po powrocie trwających wywołań systemowych (kod 130).

### Drzewo

```powershell
.\target\release\diskacre.exe --tree --workers 4 'D:\Dane'
```

`--tree` włącza arenę węzłów i agregację poddrzew. Wynik zawiera dodatkowy obiekt `tree` z liczbą zarejestrowanych wpisów, sumą znanych bajtów, stanami `incomplete` i `overflow`, listą `coverage_issues` oraz maksymalnie dziesięcioma największymi bezpośrednimi dziećmi korzenia. Przy luce `known_bytes` obejmuje tylko znane dane; przy przepełnieniu agregatu `known_bytes` ma wartość `null`.

### MFT (eksperymentalne, wymaga administratora)

#### Wybór silnika w oknie

Widok startowy pobiera pojemność i wolne miejsce w tle. „Skanuj” przy dysku uruchamia Win32. Zajętość wolumenu i suma rozmiarów logicznych na mapie mogą się różnić, np. przy plikach rzadkich.

Aby wybrać MFT, uruchom aplikację jako administrator i wybierz literę dysku na górnym pasku. Kliknij „Skan MFT”. Opcja obejmuje jeden cały lokalny wolumen NTFS. Foldery i „Wszystkie dyski” używają Win32. „Odśwież” zachowuje MFT dla tego samego źródła. Gdy nie można rozpocząć odczytu MFT, program może przejść na Win32. Po opublikowaniu części drzewa błąd kończy skan z wynikiem częściowym. Panel pominięć pokazuje zbiorczą informację o MFT. Procent postępu dotyczy bloków MFT.

Do porównań w osobnych procesach ustaw na czas uruchomienia zmienną procesu `DISK_GUI_PROFILE` na `win32` albo `mft` i użyj konsolowego wariantu z GUI, np. `diskacre.exe --gui --workers 16 F:\`. Okno czeka 650 ms, rozpoczyna skan i zamyka się po wypisaniu JSON. Sprawdź pole `backend`. Czas `first_paint_ms` biegnie od utworzenia sesji do pierwszego zlecenia rysowania widocznego kafelka. `elapsed_ms` kończy się przy zamknięciu skanu. `ready_ms` to chwila narysowania mapy gotowego wyniku, liczona od tego samego początku. `blocked_ms` to łączny czas, przez który skaner czekał, aż okno zwolni dane. Przy MFT dochodzą etapy: `mft_open_ms` (przygotowanie woluminu), `mft_first_ms` (pierwsze rekordy), `mft_wait_ms` (czekanie na dysk) i `mft_build_ms` (budowa drzewa). `peak_ws` i `end_ws` obejmują cały proces GUI w bajtach. `DISK_GUI_PROFILE_VIEW=full` włącza na czas pomiaru drzewo, listę i mapę zamiast samej mapy. `DISK_GUI_PROFILE_RUNS=n` powtarza skan n razy w tym samym oknie i wypisuje JSON po każdym, więc kolejne przebiegi zastępują istniejący wynik. Usuń zmienne po benchmarku.

Pomiar na `F:` (NVMe, 20 mln plików, 2026-12-29, administrator): sam odczyt MFT 20,6 GB trwa 6,72 s (3,06 GB/s), pełny skan `--mft` 6,95 s, a skan w oknie 6,92–6,95 s niezależnie od układu okna i liczby powtórzeń. Skaner czeka na okno łącznie ok. 1 ms na skan. Mapa gotowego wyniku pojawia się 8–13 ms po końcu skanu (wcześniej 120–200 ms), bo skaner i budowanie widoków budzą okno od razu, a nie przy następnym takcie zegara. Wersja sprzed przebudowy skanera Win32 daje te same czasy skanu (6,94–6,96 s). Na `E:` (SATA) odczyt 20,5 GB trwa 37,4 s, a cały skan 37,6 s, więc o czasie decyduje dysk. Zwykły skan po restarcie trwał tam 18,2 s.

Skan MFT uruchomiony po zwykłym skanie tego samego dysku jest dłuższy: przy pierwszym surowym odczycie przez nowy uchwyt woluminu NTFS opróżnia swoją pamięć podręczną. Na `F:` trwa to 1,2–1,5 s zamiast 0,04 s (skan 8,3 s zamiast 6,9 s), na `C:` 2,3–2,5 s zamiast 0,1 s. Odczyt sektora rozruchowego tego nie wywołuje, a tryb udostępniania, buforowanie, `FILE_FLAG_BACKUP_SEMANTICS`, `FILE_FLAG_SEQUENTIAL_SCAN` i `FSCTL_ALLOW_EXTENDED_DASD_IO` niczego nie zmieniają. Po takim opróżnieniu następny zwykły skan `F:` trwa ok. 550 ms zamiast ok. 370 ms. Pasek stanu pokazuje wtedy „Windows przygotowuje wolumin do odczytu MFT.”, a panel diagnostyki podaje etapy skanu MFT i czas, przez który skaner czekał na okno.

#### Pomiar odczytu i kolejka IOCP

W konsoli administratora `diskacre.exe --mft-read F:` mierzy odczyt fizycznych zakresów MFT bez parsera i budowania drzewa. Przygotowanie mapy, uchwytów i buforów jest poza pomiarem czasu. Pole `bytes` pomija zakresy sparse. Wynik zawiera czas, GB/s, liczbę zleceń i szczyt pamięci procesu. Domyślnie czytnik testowy używa 4 równoległych zleceń po 1024 KiB, odbieranych w kolejności wysłania przez OVERLAPPED. Zmienna procesu `DISK_MFT_IO` przyjmuje rozmiar w KiB i głębokość, np. `512,8` (potęgi dwójki od 256 do 4096 KiB, głębokość 1–64). Skrypt `.\bench-mft.ps1 -Drive F: -Repeats 1` wykonuje 22 pełne odczyty i przywraca poprzednią wartość zmiennej. Każdy pomiar uruchamia osobny proces.

Pełny skan `--mft` domyślnie używa IOCP z 4 zleceniami po 1 MiB. Zmienna procesu `DISK_MFT_IOCP` wybiera głębokość 1–64, a wartość 0 włącza poprzedni odczyt z wyprzedzeniem w wątkach parsera. Parametry dobrano na F: NVMe. Inne nośniki mogą mieć inne optimum. Oba tryby wymagają tylko odczytu, bez zmian ustawień systemu. W trybie IOCP `worker_read_ms` obejmuje oczekiwanie parserów na bufory i obsługę fragmentów. Czasy wątków nakładają się.

#### Benchmark parsera w RAM

Uruchom `diskacre.exe --mft-ram F:` jako administrator. Program czyta całą tablicę MFT tylko do odczytu, partiami po 192 MiB. Każdą partię przetwarza na dwóch identycznych kopiach wejścia, najpierw jednym wątkiem, następnie maksymalnie sześcioma. Dane rekordów pozostają w procesie. Pole `serial_ms` podaje sumę czasów parsowania jednowątkowego, a `parallel_ms` sumę czasów równoległych wraz z utworzeniem i zakończeniem wątków w każdej partii. Pomiary obejmują naprawę końcówek sektorów (USA), odczyt atrybutów, dekodowanie nazw i zliczanie klas rekordów. Wykluczają odczyt dysku, przygotowanie kopii, łączenie rozszerzeń i budowę drzewa. Szczyt RAM obejmuje oba bufory, więc do pomiaru pamięci pełnego skanu użyj osobno `--mft F:`.

#### Pełny skan

Wątek IOCP przekazuje gotowe bufory bez kopiowania do maksymalnie sześciu wątków parsera. Każdy ma ograniczoną kolejkę oraz osobny uchwyt do obsługi bloków przecinających granice zakresów MFT. Drzewo powstaje w kolejności numerów rekordów. Pliki z listą atrybutów dołączają na końcu, gdy skan minął już wszystkie rekordy rozszerzeń, więc nie wymagają osobnych odczytów. Na `C:` (1,3 mln plików, 2026-12-29) skróciło to skan z 10,5 do 8,4 s. Każda nazwa POSIX to osobne twarde dowiązanie, także obok nazwy Win32. Wątki przygotowują grupy kolejnych plików z tym samym katalogiem nadrzędnym i przekazują do dwóch bloków na wątek przez kolejkę. Dla typowego pliku z jedną nazwą Win32 lub POSIX parser używa wspólnego bufora nazw w obrębie bloku. Drzewo łączy pliki i aktualizuje statystyki całej grupy jednocześnie. Sprawdza granice atrybutów i poprawność list przebiegów bez kopiowania niepotrzebnych wartości. Rekordy z wieloma nazwami lub listą atrybutów przechodzą przez pełny parser.

Dla ciągłych bloków każdy wątek zleca przez `OVERLAPPED` odczyt kolejnego przydzielonego bloku przed rozpoczęciem analizy bieżącego. Przy przerwaniu skanu wątek anuluje oczekujący odczyt i czeka na zakończenie operacji. Dla rekordów z listą atrybutów skaner szuka rozszerzeń w bieżącym i maksymalnie 16 kolejnych przeanalizowanych blokach. Poza tym zakresem odczytuje rekord bezpośrednio. W obu przypadkach sprawdza numery sekwencji i odwołanie do rekordu bazowego.

W JSON pole `elapsed_ms` mierzy czas skanu przed utworzeniem podsumowania. Pola `worker_read_ms` i `worker_parse_ms` sumują czasy wątków podczas obsługi odczytów i parsowania. Operacje zachodzą na siebie. Pole `extension_hits` liczy odwołania obsłużone z pamięci, a `extension_reads` próby dodatkowego odczytu rekordu rozszerzonego przy budowaniu drzewa. Są to liczniki logiczne, bez odczytów rozruchowych i danych samej listy atrybutów. Pole `resolve_ms` mierzy obsługę list atrybutów w wątku głównym. Zachowane dla zgodności `worker_resolve_ms` wynosi teraz zero. Pola `wait_ms` i `build_ms` mierzą czas oczekiwania na bloki i budowy drzewa w wątku głównym. `peak_working_set_bytes` i `working_set_bytes` oznaczają szczyt i bieżący rozmiar zestawu roboczego procesu przed serializacją.

```powershell
# w konsoli uruchomionej jako administrator
.\target\release\diskacre.exe --mft E:
```

`--mft <DRIVE>` skanuje **cały lokalny wolumen NTFS** bezpośrednio z `$MFT` (bez chodzenia po katalogach): otwiera `\\.\X:` z `FILE_FLAG_NO_BUFFERING`, czyta rekord 0 i runlistę `$MFT`, parsuje rekordy FILE (fixup USA, `$STANDARD_INFORMATION`, `$FILE_NAME`, `$DATA`, `$ATTRIBUTE_LIST` — także nierezydentna) i buduje zwykłe `Tree` + JSON (`mode:"mft"`, `files`, `directories`, `bytes`, `issues`, `records_total`, `in_use`, `free`, `extensions`, `attr_list`, `orphans`, `invalid`, `complete`, `tree`). Semantyka jak Win32: rozmiar logiczny (EOF strumienia domyślnego), hardlinki jako osobne wpisy, katalogi-reparse z `mark_gap` bez schodzenia, rekordy systemowe 0–15 pomijane, sieroty liczone i `mark_gap(root)`. Kody wyjścia: `0` OK, `5` brak uprawnień administratora, `2` złe argumenty/nie-NTFS, `1` błąd I/O lub uszkodzone dane, `130` Ctrl+C. **Domyślny skaner to Win32. GUI udostępnia też osobny skan MFT.** Uwaga wydajnościowa: `$MFT` to ~1 KiB na rekord, więc na wolnym nośniku SATA 20 mln plików to ~20,5 GB i ~37–41 s (nasz Win32 na tym samym benchmarku: 18,4 s zimno); MFT ma sens na szybkim NVMe i jako podstawa przyszłego indeksu. Test porównawczy MFT vs Win32 (wymaga admina): `set DISK_MFT_VOLUME=E:` i `cargo test --locked mft_and_win32_scans_agree_on_local_volume -- --ignored`.

### Golden A1

```powershell
.\target\release\diskacre.exe --golden "$env:TEMP\golden-01" --variant complete
.\target\release\diskacre.exe --golden "$env:TEMP\golden-02" --variant gap
.\target\release\diskacre.exe --golden "$env:TEMP\golden-03" --variant reparse
```

`--golden <BASE>` tworzy w katalogu, który nie istnieje lub jest pusty, deterministyczny fixture (`a.bin` 4 KiB, hardlink `a-link.bin`, `b.bin` 1 KiB; wariant `gap` dodaje katalogowy punkt reparse, `reparse` tworzy korzeń będący junctionem), skanuje go i porównuje wynik z `manifest.json`: sumę znanych bajtów, liczbę plików, status (`complete`/`partial`/`failed`) i wpisy. Wynik to JSON z polem `matched`; kod wyjścia 0 przy zgodności, 1 przy różnicy, 2 przy błędnych argumentach. Opcje: `--variant complete|gap|reparse`, `--seed N` (domyślnie 7). Katalog fixture nie jest usuwany automatycznie.

### Pomiar skali i profil

```powershell
.\target\release\diskacre.exe --scale "$env:TEMP\scale-10k" 10000 --seed 7
.\target\release\diskacre.exe --profile "$env:TEMP\scale-10k\tree" --repeats 5 --workers 4
.\target\release\diskacre.exe --profile-cancel "$env:TEMP\scale-10k\tree" --workers 4 --after-entries 500
```

`--scale <BASE> <ENTRIES> [--seed N]` tworzy w katalogu, który nie istnieje lub jest pusty, deterministyczny zbiór `ENTRIES` plików (0–255 B, katalogi `dNNN/dNNN/fNNNN.bin`, manifest w `BASE\scale-manifest.json`, skanowane drzewo w `BASE\tree`). `--profile <ROOT>` wykonuje `N` pełnych skanów przez `ScanSession` i raportuje czasy w ms (mediana, min, max, próbki), liczniki oraz pamięć procesu (`GetProcessMemoryInfo`, próbkowaną w każdej iteracji przy żywym drzewie: `peak_working_set_bytes`, `private_bytes`, `peak_private_bytes`). Dodatkowo raportuje fazy (mediana z powtórzeń / liczniki z ostatniego przebiegu): `apply_ms` (dołączanie gotowych grup do drzewa), `finalize_ms` + `finalize_count` (inkrementalna finalizacja), `drain_ms` (ostatnie grupy + terminal), `join_ms` (join workerów) i `batches` (liczba dołączonych porcji). `--profile-cancel <ROOT>` anuluje skan po `--after-entries` wpisach i mierzy opóźnienia: do fazy „Anulowanie…”, do terminala i do zakończenia wątku skanu.

Po zakończeniu skanu dymek z nazwą, typem i rozmiarem kafelka pojawia się przy kursorze po 20 ms. Dodatkowe dane są uzupełniane w tle. W widoku listy podsumowanie na pasku stanu nadal ma opóźnienie 250 ms. Dla folderu pokazuje liczbę plików, podfolderów, pustych plików i średni rozmiar, a dla pliku dostępny przydział i datę zapisu. Zmiana kafelka przerywa oczekiwanie na poprzedni wynik. Panel „Szczegóły” pobiera dane zaznaczenia bez opóźnienia. Atrybuty i rozmiar logiczny pochodzą ze skanu. Daty, identyfikator, liczba dowiązań oraz przydział pliku pochodzą z odczytu metadanych w tle i mogą odzwierciedlać późniejsze zmiany. Dostępność pól zależy od systemu plików i uprawnień. Pamięć podręczna mieści 1000 wyników i jest czyszczona przy nowym skanie. Dla folderu aplikacja liczy pliki, podfoldery, puste pliki i średni znany rozmiar z całego zeskanowanego poddrzewa. Nie sumuje fizycznego przydziału folderu.

**Dziennik RAM.** Włącz „Dziennik pamięci” w menu „⋯” przed skanowaniem. Wyłącz go, żeby zakończyć zapis. „Pokaż plik dziennika” wskazuje plik w Eksploratorze. Każda sesja tworzy nowy plik w `%TEMP%\DiskAcre-RAM-*.csv`. W trybie `--profile` ustaw zmienną środowiskową `DISK_RAM_LOG` na ścieżkę nowego pliku CSV. Logger nie zapisuje nazw ani ścieżek skanowanych wpisów.

- Czas `ms` biegnie od uruchomienia rejestracji. Zapis obejmuje powiększenia buforów po partii wpisów (`grow`), postęp co około 100 ms, początek końcowej agregacji (`finalize`) i wynik (`terminal`). Wiersze `map` i `list` powstają w GUI co około 250 ms. `start` i `stop` opisują sam proces. `dropped` liczy pominięte próbki przy przeciążeniu kolejki.
- Kolumny z końcówką `_B` podają bajty. `working_set_B` to bieżąca pamięć rezydentna procesu, `peak_working_set_B` to szczyt od uruchomienia procesu, a `private_B` to prywatna pamięć zatwierdzona. Nie sumuj tych wartości.
- `nodes` i `names` opisują rekordy drzewa i nazwy UTF-16. `used` to zajęta część bufora, `capacity` to jego cała pojemność, która nie musi być jednocześnie w RAM. `scan_aux_B` uwzględnia indeks katalogów, kolejkę zmienionych folderów i pominięcia. Pola `est` szacują pamięć struktur interfejsu. Lista przechowuje kolejność wpisów i ostatni widoczny zakres do 256 wierszy. Logger uwzględnia pojemności ich buforów tekstowych. Indeks pozycji powstaje przy pierwszym wyszukaniu wiersza. Puste pola oznaczają brak pomiaru. Zestawienie nie obejmuje wszystkich alokacji bibliotek i renderera.

Rekordy drzewa są przechowywane w blokach po 524 288 wpisów (16 MiB na Windows x64). Pierwszy blok rośnie stopniowo. Dodanie następnego bloku nie przenosi wcześniejszych rekordów. W dzienniku `nodes_capacity_B` obejmuje pojemność wszystkich bloków rekordów, bez tablicy ich deskryptorów. Rekord zajmuje **32 bajty** (32-bitowe identyfikatory, `name_start: u32`, ogony list dzieci katalogów w bocznej mapie z cache ostatniego rodzica). Nazwy UTF-16 leżą w blokowej arenie po 4 194 304 jednostki (8 MiB) — nazwa nie przekracza granicy bloku, a `names_capacity_B` to suma pojemności bloków. Akumulatory katalogów (`DirAcc`: suma znanych bajtów, liczniki overflow/niekompletnych dzieci) i statystyki poddrzew (`DirStats`) leżą w bocznej strukturze; `finalize` jest inkrementalny — przelicza brudny katalog z akumulatora O(1) i propaguje deltę do rodzica (bez ponownego sumowania dzieci). Arena nazw ma jawny limit 2³² jednostek; limit drzewa to 4 294 967 295 wpisów łącznie z korzeniem. Po osiągnięciu limitu pominięcia są raportowane, a wynik jest częściowy.

Pomiar mapy po skanie wymaga syntetycznego drzewa z co najmniej 100 000 plików. Ustaw `$env:DISK_MAP_FIXTURE` na katalog `tree` utworzony przez `--scale`, a następnie uruchom `cargo test --release --locked --features gui --target-dir target/gpui-release measure_dense_map -- --ignored --nocapture`. Test podaje czas obliczenia układu i przygotowania danych do malowania oraz czas 10 000 prób wskazania kafla. Pomiar nie obejmuje skanowania, budowania pierwszej listy ani renderowania przez GPU.

`profile.ps1` uruchamia całą macierz skal (domyślnie 10k i 100k, `-IncludeMillion` dodaje 1M) i zapisuje `profile-report.json`. Z powłoki PowerShell:

```powershell
.\profile.ps1 -Scanner .\target\release\diskacre.exe -OutputDirectory "$env:TEMP\disk-profile-01" -FixtureDirectory "$env:TEMP" -Scales @('10000','100000') -Repeats 5 -Workers 4
```

`profile.ps1` ustawia dla każdego przebiegu `DISK_RAM_LOG` (CSV dziennika RAM w katalogu wyników), sprawdza zgodność `files`/`directories`/`known_bytes` z manifestem fixture i rozdziela w raporcie pierwszy przebieg (`first_ms`) od mediany ciepłych (`warm_median_ms`); nowe pola fazowe (`apply_ms`, `finalize_ms`, `drain_ms`, `join_ms`, `batches`) są w `scales[]` i w osobnej tabeli fazowej. W raporcie sekcja `hypotheses` trzyma cele prototypu (pierwsza mapa 100k ≤1 s, p95 klatki dla 2 000 kafli ≤16,7 ms, wejście-widok ≤100 ms, 1M ≤600 MiB, anulowanie ≤100/≤500 ms) jako hipotezy do porównania, nie zmierzone wyniki.

### Smoke canvas

```powershell
.\target\release\diskacre.exe --smoke
```

Osobne okno GPUI renderujące syntetyczny canvas 500, 2 000 lub 5 000 prostokątów (klawisze `1`/`2`/`3` lub przyciski), z odczytem skali DPI, zaznaczaniem klikniętego kafla i powrotem do menu (`Esc`/`Wróć`). Służy do sprawdzenia renderu, zmiany DPI (100/150/200%) i kliknięć bez danych z dysku.

## Moduły

- `src/scan.rs` — protokół skanu aplikacji: generacje `ScanId`, `ScanData` pod blokadą odczyt/zapis (`SharedData`), `TreeSink` (wątek skanu zapisuje rekordy i nazwy wprost do wspólnej areny), `Linker` (dołącza gotowe grupy do drzewa w krótkich krokach i co pewien czas przelicza sumy), anulowanie, metryki faz oraz `ScanSession`.
- `src/walk.rs` — równoległe przejście katalogów: kolejki LIFO wątków z podkradaniem starszej połowy, `Gate` (dobiera na bieżąco liczbę jednoczesnych otwarć folderów, bo na ciepłym cache tłum wątków walczy o blokady systemu) i cecha `Sink` odbierająca wpisy.
- `src/slab.rs` — bloki pamięci o stałych adresach, do których wiele wątków pisze jednocześnie w rozłącznych zakresach. Pamięć pochodzi wprost z systemu, w miarę możliwości w stronach 64 KiB.
- `src/view.rs` — budowa listy i mapy jednego folderu: ten sam kod działa bezpośrednio dla małych folderów i w tle (`Job`) dla dużych. Czyta drzewo krokami po 8192 wpisy, a sortuje bez blokady i na kilku wątkach.
- `src/wake.rs` — powiadomienie budzące okno, gdy skan osiągnie stan końcowy albo widok budowany w tle jest gotowy. Zegar okna zostaje tylko do postępu i prac porządkowych.
- `src/layout.rs` — deterministyczny squarified treemap, `Pozostałe` z liczbą i sumą wpisów, wspólny bufor prostokątów, `LayoutStore` odrzucający nieaktualne klucze; `compute_nested_layout`/`compute_ranked_layout` (najwyższy poziom już ograniczony do największych wpisów, nazwy bez kopiowania, preflight budżetu `count_positive` przed pobieraniem dzieci).
- `src/lang.rs` i `src/lang/*.txt` — języki okna. Kluczem jest tekst angielski w kodzie (`tr!`, a z liczbą `trn!`), a każdy inny język to plik z wierszami `English = tłumaczenie`. Testy pilnują, żeby każdy tekst z kodu był we wszystkich plikach, z tymi samymi miejscami na wartości i właściwą liczbą form mnogich. W testach domyślnym językiem jest polski.
- `src/filter.rs` — filtry, sumy dopasowań i bazy, pokrycie oraz szczegóły wpisu/luki (bez I/O); szybka ścieżka ASCII dopasowania bezpośrednio na UTF-16 (`consider_ascii`) z zachowaniem równoważności Unicode.
- `src/app.rs` — model aplikacji: źródło i sterowanie skanem, nawigacja i historia, breadcrumb, Eksplorator, otwieranie plików w domyślnej aplikacji (`open_file`/`open_file_with`), czas skanu (`elapsed_text`), filtry, mapa, fokus i klawiatura (testowany bez GPUI); przypięta rewizja + throttling widoku (150 ms w skanie), szybkie ścieżki bez blokady `view_cache`/`ensure_layout`/`hit_test_tile`, przejmowanie list i map zbudowanych w tle, inkrementalny cache `issue_rows` i LRU 6 układów.
- `src/ui.rs` — okno GPUI na `AppModel` (zwarty pasek narzędzi, zagnieżdżone kafle, fonty z `assets/fonts`), `MapBase` niezależny od zaznaczenia (`MapCache` — zmiana zaznaczenia ~3 µs), cache tekstów/aria w `AppView`, zero-allokacyjny `tile_kind`; `src/smoke.rs` — syntetyczny canvas; `src/fixture.rs` + `src/golden.rs` — golden A1 i harness; `src/profile.rs` — pomiary skanu, pamięci, faz i anulowania.
- `src/tree.rs`, `src/tree_scan.rs`, `src/windows.rs` — model drzewa (32-bajtowy rekord, wspólna arena rekordów i nazw, inkrementalny `finalize`, `DirStats`, `path` jednym buforem), podsumowanie `--tree`, enumeracja Win32 przez `NtQueryDirectoryFile(FileDirectoryInformation)` (64-bajtowy nagłówek, 64 KiB bufor, jeden `verify` na katalog przez `FileAttributeTagInfo`), `local_drives()` i `open_with_default_app()` (`ShellExecuteW`).
- `src/mft.rs` — eksperymentalny backend MFT (`--mft <DRIVE>`): geometry wolumenu NTFS (`FSCTL_GET_NTFS_VOLUME_DATA`), czytnik `FILE_FLAG_NO_BUFFERING` (wyrównane bufory), runlista `$MFT`, parser rekordów FILE (USA fixup, `$FILE_NAME`, `$DATA`, `$ATTRIBUTE_LIST`, reparse), budowa `Tree` z pending/sierotami; testy syntetyczne i opcjonalny test porównawczy MFT vs Win32.
- `assets/fonts/` — osadzone IBM Plex Sans i JetBrains Mono NL (SIL OFL 1.1, licencje w katalogu); `layout.rs` ma obok płaskiego API `compute_nested_layout`/`NestedSnapshot`/`NestedLayoutStore` do zagnieżdżonej mapy.

## Bramki jakości i publiczne wydanie

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\gate.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\package.ps1 -OutputDirectory D:\Wydania\DiskAcre-0.1.0
```

`gate.ps1` uruchamia po kolei `cargo fmt --all -- --check`, clippy/test bez feature'ów, clippy/test z `gui`, build debug i release z `gui`; logi każdego kroku i `gate-summary.json` trafiają do `-LogDirectory` (domyślnie nowy katalog w `%TEMP%`). `package.ps1` wymaga nowego albo pustego `-OutputDirectory` i narzędzia `cargo-about`. Wykonuje bramki, a potem buduje pliki do publikacji:

- `DiskAcre.exe` — jeden plik z `diskacre-gui` (samo okno, statyczne CRT),
- `DiskAcre-<wersja>-x64.zip` — program, `README.txt` po angielsku i polsku (wzór: `assets/release/README.txt`), licencje programu (MIT i Apache 2.0) i bibliotek,
- `THIRD-PARTY-LICENSES.txt` — licencje bibliotek i czcionek. Publikuj go obok samego EXE, bo tego wymagają licencje,
- `SHA256SUMS.txt` — sumy kontrolne.

Folder `internal` (logi i `package-report.json`) nie jest do publikacji. Skrypt zamienia ścieżki kompilacji i przerywa pracę, gdy w EXE zostanie nazwa konta, komputera albo folder projektu. `-SkipGates` pomija bramki. `-PublicTargetDir` wskazuje katalog buildu.

Ikonę i opis pliku dodaje `build.rs`. Ikonę rysuje `assets/icon/make-icon.ps1`. Wersję z `Cargo.toml` pokazują właściwości pliku oraz okno Diagnostyka.

Program nie ma podpisu cyfrowego, więc Windows ostrzega przy pierwszym uruchomieniu.

Pojedyncze bramki można też uruchomić ręcznie:

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo clippy --locked --features gui --all-targets --target-dir target/gpui-debug -- -D warnings
cargo test --locked --features gui --target-dir target/gpui-debug
cargo build --locked --release --features gui --target-dir target/gpui-release
```

`--target-dir` jest opcjonalny (osobny katalog cache przyspiesza build GPUI).

## Benchmark

```powershell
.\bench.ps1 -Scanner .\target\release\diskacre.exe -OutputDirectory "$env:TEMP\diskacre-run-01"
```

Skrypt tworzy katalog z dwoma syntetycznymi drzewami i zapisuje próbki oraz manifest. Katalog docelowy musi być nowy. Domyślna macierz porównuje 1, 2, 4, 8 workerów oraz domyślną politykę (największa potęga dwójki ≤ 80% rdzeni, np. 16 na 20 wątkach) po rozgrzaniu systemowego cache. Warto wybrać katalog na nośniku, który ma być mierzony.

Build release używa `[profile.release]`: `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "unwind"` (unwind jest potrzebny dla `catch_unwind` w wątkach skanu).

Czas skanu Win32 z budową drzewa (2026-12-29, ciepły cache, 16 wątków, stara i nowa wersja na przemian, `--profile`):

| Wolumin | Przed przebudową | Po przebudowie |
| --- | --- | --- |
| `F:\benchmark` — 20 mln plików, 45 697 katalogów | 667–894 ms | 356–378 ms |
| `C:\` — 667 tys. plików, 187,5 tys. katalogów | 2205–2340 ms | 1604–1710 ms |
| `D:\` — 1,49 mln plików, 124 tys. katalogów | 630–659 ms | 604–642 ms |

Podane są skrajne mediany serii. Na `D:\` różnica mieści się w rozrzucie pomiarów. Dołączanie wyników do drzewa zajmuje na `F:\benchmark` około 15 ms zamiast 680 ms, bo wątki skanu zapisują rekordy od razu na docelowe miejsce. Szczyt zestawu roboczego: 994 MB (przedtem 996 MB). Zimnego odczytu po tej zmianie nie mierzono. Wcześniejszy pomiar po restarcie dał 18,2 s.

Kolejne zmiany z 2026-12-30, ten sam sprzęt:

| Operacja | Przed | Po |
| --- | --- | --- |
| Skan `F:\benchmark`, 20 mln plików (stary i nowy exe na przemian) | 357–362 ms | 332–336 ms |
| Usunięcie z wyniku ok. 5000 plików z tylu samo folderów (`C:\`) | 2163 ms | 7,5 ms |
| Etap wstępny duplikatów, pliki otwierane pierwszy raz | 354 pliki/s | 974 pliki/s |
| Eksport CSV, 20 mln plików | 15,4 s | 3,6–4,4 s |
| Otwarcie zapisanego skanu, 20 mln plików | 2,2 s | 1,3 s |

Na drzewie z 1,46 mln plików czas skanu się nie zmienił. Skan `--mft` też nie: `F:` 7,05–7,08 s w obu wersjach, `C:` ok. 8,7–9,0 s (stary i nowy exe na przemian, administrator). Wynik MFT porównany plik po pliku ze zwykłym skanem na `E:` i `F:` różni się tylko zawartością `System Volume Information`, której zwykły skan nie może otworzyć.

Klatki okna rysowane w pamięci (`measure_frames`, 1900×1000, ten sam sprzęt), najdłuższe zajęcie wątku okna:

| Sytuacja | Przedtem | Teraz |
| --- | --- | --- |
| Start ponownego skanu 20 mln plików | 45–51 ms | ~1 ms |
| Wejście do folderu z milionem plików | 255–273 ms | 7 ms (widok gotowy po ~70 ms) |
| Sortowanie miliona plików | 340–469 ms | 7 ms (gotowe po ~65 ms) |
| Litera filtra na milionie plików | 31–33 ms | 6 ms (gotowe po ~30 ms) |
| Klatka w trakcie skanu `C:\` | 12–19 ms | 4–6 ms |

Mniejsze pomiary (fixture 100k/200k): układ gęstej mapy 105–154 µs (1920×1080, 393 kafle) i 0,94 ms (3840×2160, 1924 kafle); `MapBase` 35–150 µs; zmiana zaznaczenia 2,8 µs; `hit_test_tile` ~0,24–1,03 µs/szt.; filtr na 10 000 nazw 0,10–0,24 ms. Testy pomiarowe (`#[ignore]`): `measure_dense_map`, `measure_view_buffers`, `measure_filter_evaluation`.
