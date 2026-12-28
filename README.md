# Analizator dysku — skaner i aplikacja GPUI

Narzędzie na Windows 11 x64 w Rust: skaner metadanych drzewa katalogów (CLI) oraz okno analizatora w GPUI (`--features gui`). Miara domyślna to logiczne bajty strumienia pliku; hardlinki są liczone osobno, a niedostępne dane są jawną luką, nigdy zerem. Skan nie odczytuje treści plików, nie schodzi przez katalogowe punkty reparse i nie pobiera placeholderów.

## Budowa

```powershell
cargo build --release --locked                      # CLI (--golden działa też tutaj)
cargo build --release --locked --features gui       # CLI + okno GPUI (--gui, --smoke)
```

Przypięte zależności: `gpui` i `gpui_platform` w wersji `0.3.0`, target MSVC. W repozytorium nie ma jeszcze zacommitowanej historii.

## Aplikacja (okno GPUI)

```powershell
.\target\release\disk-dfs.exe --gui --workers 4 'D:\Dane'   # ścieżkę można pominąć: --gui
```

W buildzie z `gui` uruchomienie exe **bez żadnych argumentów** (np. dwuklik na `AnalizatorDysku.exe` z paczki portable) od razu otwiera okno aplikacji — własna konsola jest wtedy ukrywana, jeśli proces jest jedynym w konsoli (gdy uruchamiasz z terminala, terminal zostaje). Buildy są linkowane ze **statycznym CRT** (`.cargo/config.toml`: `-C target-feature=+crt-static`), więc nie wymagają `VCRUNTIME140.dll` ani VC++ Redistributable — zależą tylko od systemowych DLL Windows 11.

Ścieżka z CLI jest tylko wpisana w polu „Źródło" — skan zaczyna jawna akcja (`Skanuj` albo Enter w polu źródła). Bez `--workers` skan używa największej potęgi dwójki nieprzekraczającej 80% rdzeni logicznych (system dostaje co najmniej 1/5 rdzeni wolnych): np. 20 rdzeni → 16 workerów, 16 → 8, 8 → 4, 4 → 2. Jawne `--workers N` nadpisuje tę politykę. Okno ma ciemny motyw, domyślnie otwartą mapę i osadzone fonty **IBM Plex Sans** i **JetBrains Mono NL** (`assets/fonts`, SIL OFL 1.1). Elementy okna:

- **Źródło** — pasek widoczny na starcie i po wybraniu `Dyski`. Zawiera pole źródła, skróty lokalnych dysków (`C:\`, `D:\`…), `Wszystkie dyski` (skanuje wszystkie lokalne dyski stałe i wymienne jednocześnie, w jednej generacji; na mapie/liście widać je pod syntetycznym korzeniem „Wszystkie dyski"), `Skanuj`/`Skanuj ponownie`, `Anuluj`.
- **Nawigacja** — strzałki wstecz, dalej i w górę, `Dyski`, klikalna ścieżka, `Odśwież` lub `Anuluj`, `Filtr`, `Lista`/`Mapa` i `Pominięcia (N)`. Pasek pod wynikami pokazuje ścieżkę, rozmiar i dostępny udział. `Powiększ` wchodzi do wybranego folderu. `Szczegóły` otwiera panel boczny, a `Pokaż w Eksploratorze` wskazuje wpis w systemie.
- **Filtry** — pola są widoczne podczas edycji oraz przy aktywnych kryteriach lub błędzie. Nazwa (podciąg, bez względu na wielkość liter), rozszerzenie (pliki), minimalny rozmiar (≥). Kryteria tekstowe są łączone OR, próg działa AND. Błędny próg pokazuje błąd i zostawia poprzedni filtr. Wpisy o nieznanym rozmiarze przy progu trafiają do „nierozstrzygniętych", nigdy jako 0 B. Podsumowanie pokazuje sumę dopasowań i sumę bazową.
- **Lista** — dzieci bieżącego folderu (znane rozmiary malejąco, potem nierozstrzygnięte), zaznaczenie znacznikiem `▸ `; pliki z rozszerzeniem mają kolorowy **badge rozszerzenia** (kolor kategorii jak na mapie; „Katalog"/„Plik" zostają dla katalogów i plików bez rozszerzenia). Pojedynczy klik wybiera; **podwójny klik na katalogu (albo Enter) wchodzi do katalogu, podwójny klik na pliku otwiera plik w domyślnej aplikacji systemowej** (`ShellExecuteW` „open").
- **Mapa** — deterministyczny squarified treemap z **zagnieżdżonymi kaflami** (jak w SpaceSniffer, z umiarem): domyślnie widać do **2 poziomów** (wpisy bieżącego folderu i ich dzieci). Przyciski `−` i `+` w nagłówku mapy lub skróty `Ctrl+-` i `Ctrl++` zmieniają limit od 1 do 4 bez ponownego skanowania. Małe kafle pozostają niepodzielone. Podział odbywa się automatycznie, z progami malejącymi z głębokością (108×70 → 86×56 → 59×39 px) i adaptacyjnym paskiem nagłówka/marginesem rosnącymi z rozmiarem kafla (14–34 px / 3–8 px); duży kafel z jednym dzieckiem (≥ 12 000 px²) też jest dzielony, żeby nie zostawał pusty kafel. Na poziomie 0 własne kafle dostaje maks. 719 pozycji + `Pozostałe` (razem do 720; członkowie dostępni przez listę), z jednego katalogu branych jest najwyżej 320 największych dzieci; łączny budżet to `TILE_TARGET = 2000` kafli (hipoteza do pomiaru) z rezerwą na zagnieżdżenia. Foldery są bursztynowe, pliki mają odcienie niebieskiego. Kreskowany kafel `Pozostałe` otwiera listę. Złoty obrys wskazuje zaznaczenie. Pasek stanu pokazuje nazwę i rozmiar kafla pod kursorem. **Etykiety** zależą od dostępnego miejsca. Pliki i foldery bez widocznych dzieci pokazują rozmiar w drugim wierszu, jeśli jest miejsce. Rozwinięte foldery mają rozmiar w nagłówku. Na szerokich kaflach pierwszego poziomu widać też procent znanych bajtów dopasowanych przez filtr. Wybierane są maksymalnie 192 etykiety (zawsze ze zaznaczonym), a kafle < 1,5 px i ramki (mniejszy wymiar < 6 px) są pomijane w malowaniu (zaznaczony kafel jest malowany zawsze). Kliknięcie kafla zaznacza go (najgłębszy kafel pod punktem — można zaznaczyć wnuka i otworzyć go Enterem), **dwuklik na kaflu folderu wchodzi do tego folderu** (także zagnieżdżonego), a **dwuklik na kaflu pliku otwiera plik** w domyślnej aplikacji; klik w pasek nagłówka kafla wybiera sam katalog. Mapa jest malowana jednym `canvas` z `paint_quad`; baza `MapBase` (geometria, kolory, kandydaci etykiet, „Pozostałe”) jest liczona raz na klucz układu i limit poziomów, a zmiana zaznaczenia lub hover tylko wybiera indeks kafla i podzbiór etykiet (bez ponownego `tile_kind`/`format!`), listę i panel pominięć wirtualizuje `uniform_list`. Układ jest wersjonowany kluczem (generacja, przypięta rewizja danych, folder, rewizja filtra, rozmiar i skala widoku) — nieaktualny układ nie przyjmuje kliknięć i jest zastępowany komunikatem `Aktualizowanie mapy…`.
- **Szczegóły i pokrycie** — panel szczegółów zaznaczonego wpisu lub luki (pełna ścieżka mono, rozmiar albo „Rozmiar nieznany", przyczyna, udział w dopasowaniach, badge rozszerzenia przy typie pliku), `Otwórz plik` (pliki — domyślna aplikacja systemowa przez `ShellExecuteW`), `Pokaż w Eksploratorze` (ścieżka przekazywana jako jeden argument `explorer.exe`, bez powłoki), `Otwórz folder` (katalogi inne niż bieżący), wysuwany panel pominięć i pasek statusu 24 px z kropką fazy, szczegółem, **`Czas: …`** (format `0 ms` / `1,23 s` / `2 min 05 s` / `1 h 00 min`; na żywo w trakcie skanu, po zakończeniu z `elapsed_ms`) i licznikami.

Podczas skanu widok (mapa, lista, liczniki) jest odświeżany z przypiętej rewizji danych co ~150 ms (pasek `Czas:` co ~100 ms), a `hit-test` mapy w szybkiej ścieżce nie blokuje wątku skanu; po zmianie folderu, filtra, zaznaczenia albo po zakończeniu skanu widok odświeża się natychmiast.

Klawiatura: `Tab`/`Shift+Tab` przełącza fokus (źródło → filtry → wyniki → szczegóły → pominięcia), `Enter` uruchamia skan / otwiera zaznaczony folder albo plik w domyślnej aplikacji / zatwierdza filtr, strzałki góra/dół poruszają się po liście, `Alt+Lewo`/`Alt+Prawo` to historia, `Alt+Góra` wchodzi do rodzica, `Esc` zamyka panel albo wraca fokusem do wyników. Pisanie trafia do aktywnego pola. Stany (fokus, zaznaczenie, wyłączony przycisk) mają znaczniki tekstowe i role/etykiety dostępności; ręczna sesja Narratora nie została jeszcze wykonana.

## CLI skanera

```powershell
.\target\release\disk-dfs.exe 'C:\Dane'                 # domyślna polityka workerów
.\target\release\disk-dfs.exe --workers 4 'C:\Dane'
```

Bez `--workers` skaner bierze największą potęgę dwójki ≤ 80% rdzeni logicznych (`available_parallelism()`), zostawiając systemowi co najmniej 1/5 rdzeni (np. 20 rdzeni → 16, 16 → 8, 8 → 4, 4 → 2). `--workers N` (1..=256) nadpisuje politykę (tryby `--profile`/`--profile-cancel` walidują 1..=64, domyślnie 4). Wynik to jeden rekord JSON z liczbą plików, katalogów (włącznie z korzeniem), logicznymi bajtami, lukami i pomiarami czasu. `elapsed_ms` obejmuje otwarcie korzenia, start i domknięcie workerów oraz skan; `first_file_ms` to czas do pierwszego zarejestrowanego pliku (`null` dla pustego drzewa); `queries` zlicza pobrania partii katalogowych, w tym wywołania kończące enumerację.

Jeden worker wykonuje iteracyjny DFS; przy większej puli osobne wątki I/O przejmują dostępne poddrzewa, a katalogi są otwierane względem uchwytów rodziców wewnątrz skanu. Po Ctrl+C skaner przerywa przydzielanie pracy i kończy po powrocie trwających wywołań systemowych (kod 130).

### Drzewo

```powershell
.\target\release\disk-dfs.exe --tree --workers 4 'D:\Dane'
```

`--tree` włącza arenę węzłów i agregację poddrzew. Wynik zawiera dodatkowy obiekt `tree` z liczbą zarejestrowanych wpisów, sumą znanych bajtów, stanami `incomplete` i `overflow`, listą `coverage_issues` oraz maksymalnie dziesięcioma największymi bezpośrednimi dziećmi korzenia. Przy luce `known_bytes` obejmuje tylko znane dane; przy przepełnieniu agregatu `known_bytes` ma wartość `null`.

### Golden A1

```powershell
.\target\release\disk-dfs.exe --golden "$env:TEMP\golden-01" --variant complete
.\target\release\disk-dfs.exe --golden "$env:TEMP\golden-02" --variant gap
.\target\release\disk-dfs.exe --golden "$env:TEMP\golden-03" --variant reparse
```

`--golden <BASE>` tworzy w katalogu, który nie istnieje lub jest pusty, deterministyczny fixture (`a.bin` 4 KiB, hardlink `a-link.bin`, `b.bin` 1 KiB; wariant `gap` dodaje katalogowy punkt reparse, `reparse` tworzy korzeń będący junctionem), skanuje go i porównuje wynik z `manifest.json`: sumę znanych bajtów, liczbę plików, status (`complete`/`partial`/`failed`) i wpisy. Wynik to JSON z polem `matched`; kod wyjścia 0 przy zgodności, 1 przy różnicy, 2 przy błędnych argumentach. Opcje: `--variant complete|gap|reparse`, `--seed N` (domyślnie 7). Katalog fixture nie jest usuwany automatycznie.

### Pomiar skali i profil

```powershell
.\target\release\disk-dfs.exe --scale "$env:TEMP\scale-10k" 10000 --seed 7
.\target\release\disk-dfs.exe --profile "$env:TEMP\scale-10k\tree" --repeats 5 --workers 4
.\target\release\disk-dfs.exe --profile-cancel "$env:TEMP\scale-10k\tree" --workers 4 --after-entries 500
```

`--scale <BASE> <ENTRIES> [--seed N]` tworzy w katalogu, który nie istnieje lub jest pusty, deterministyczny zbiór `ENTRIES` plików (0–255 B, katalogi `dNNN/dNNN/fNNNN.bin`, manifest w `BASE\scale-manifest.json`, skanowane drzewo w `BASE\tree`). `--profile <ROOT>` wykonuje `N` pełnych skanów przez `ScanSession` i raportuje czasy w ms (mediana, min, max, próbki), liczniki oraz pamięć procesu (`GetProcessMemoryInfo`, próbkowaną w każdej iteracji przy żywym drzewie: `peak_working_set_bytes`, `private_bytes`, `peak_private_bytes`). `--profile-cancel <ROOT>` anuluje skan po `--after-entries` wpisach i mierzy opóźnienia: do fazy „Anulowanie…”, do terminala i do zakończenia wątku skanu.

Po zakończeniu skanu dymek z nazwą, typem i rozmiarem kafelka pojawia się przy kursorze po 20 ms. Dodatkowe dane są uzupełniane w tle. W widoku listy podsumowanie na pasku stanu nadal ma opóźnienie 250 ms. Dla folderu pokazuje liczbę plików, podfolderów, pustych plików i średni rozmiar, a dla pliku dostępny przydział i datę zapisu. Zmiana kafelka przerywa oczekiwanie na poprzedni wynik. Panel „Szczegóły” pobiera dane zaznaczenia bez opóźnienia. Atrybuty i rozmiar logiczny pochodzą ze skanu. Daty, identyfikator, liczba dowiązań oraz przydział pliku pochodzą z odczytu metadanych w tle i mogą odzwierciedlać późniejsze zmiany. Dostępność pól zależy od systemu plików i uprawnień. Pamięć podręczna mieści 1000 wyników i jest czyszczona przy nowym skanie. Dla folderu aplikacja liczy pliki, podfoldery, puste pliki i średni znany rozmiar z całego zeskanowanego poddrzewa. Nie sumuje fizycznego przydziału folderu.

**Dziennik RAM.** Kliknij „RAM” przed skanowaniem, aby rozpocząć zapis i widzieć bieżący zestaw roboczy procesu. Kliknij ponownie, żeby zakończyć. „CSV” wskazuje plik w Eksploratorze. Każda sesja tworzy nowy plik w `%TEMP%\AnalizatorDysku-RAM-*.csv`. W trybie `--profile` ustaw zmienną środowiskową `DISK_RAM_LOG` na ścieżkę nowego pliku CSV. Logger nie zapisuje nazw ani ścieżek skanowanych wpisów.

- Czas `ms` biegnie od uruchomienia rejestracji. Zapis obejmuje powiększenia buforów po partii wpisów (`grow`), postęp co około 100 ms, początek końcowej agregacji (`finalize`) i wynik (`terminal`). Wiersze `map` i `list` powstają w GUI co około 250 ms. `start` i `stop` opisują sam proces. `dropped` liczy pominięte próbki przy przeciążeniu kolejki.
- Kolumny z końcówką `_B` podają bajty. `working_set_B` to bieżąca pamięć rezydentna procesu, `peak_working_set_B` to szczyt od uruchomienia procesu, a `private_B` to prywatna pamięć zatwierdzona. Nie sumuj tych wartości.
- `nodes` i `names` opisują rekordy drzewa i nazwy UTF-16. `used` to zajęta część bufora, `capacity` to jego cała pojemność, która nie musi być jednocześnie w RAM. `scan_aux_B` uwzględnia indeks katalogów, kolejkę zmienionych folderów i pominięcia. Pola `est` szacują pamięć struktur interfejsu. Lista przechowuje kolejność wpisów i ostatni widoczny zakres do 256 wierszy. Logger uwzględnia pojemności ich buforów tekstowych. Indeks pozycji powstaje przy pierwszym wyszukaniu wiersza. Puste pola oznaczają brak pomiaru. Zestawienie nie obejmuje wszystkich alokacji bibliotek i renderera.

Rekordy drzewa są przechowywane w blokach po 524 288 wpisów (16 MiB na Windows x64). Pierwszy blok rośnie stopniowo. Dodanie następnego bloku nie przenosi wcześniejszych rekordów. W dzienniku `nodes_capacity_B` obejmuje pojemność wszystkich bloków rekordów, bez tablicy ich deskryptorów. Rekord zajmuje **32 bajty** (32-bitowe identyfikatory, `name_start: u32`, ogony list dzieci katalogów w bocznej mapie z cache ostatniego rodzica). Nazwy UTF-16 leżą w blokowej arenie po 4 194 304 jednostki (8 MiB) — nazwa nie przekracza granicy bloku, a `names_capacity_B` to suma pojemności bloków. Arena nazw ma jawny limit 2³² jednostek; limit drzewa to 4 294 967 295 wpisów łącznie z korzeniem. Po osiągnięciu limitu pominięcia są raportowane, a wynik jest częściowy. Sumy są przeliczane od zmienionych katalogów do korzenia.

Pomiar mapy po skanie wymaga syntetycznego drzewa z co najmniej 100 000 plików. Ustaw `$env:DISK_MAP_FIXTURE` na katalog `tree` utworzony przez `--scale`, a następnie uruchom `cargo test --release --locked --features gui --target-dir target/gpui-release measure_dense_map -- --ignored --nocapture`. Test podaje czas obliczenia układu i przygotowania danych do malowania oraz czas 10 000 prób wskazania kafla. Pomiar nie obejmuje skanowania, budowania pierwszej listy ani renderowania przez GPU.

`profile.ps1` uruchamia całą macierz skal (domyślnie 10k i 100k, `-IncludeMillion` dodaje 1M) i zapisuje `profile-report.json`. Z powłoki PowerShell:

```powershell
.\profile.ps1 -Scanner .\target\release\disk-dfs.exe -OutputDirectory "$env:TEMP\disk-profile-01" -FixtureDirectory "$env:TEMP" -Scales @('10000','100000') -Repeats 5 -Workers 4
```

`profile.ps1` ustawia dla każdego przebiegu `DISK_RAM_LOG` (CSV dziennika RAM w katalogu wyników), sprawdza zgodność `files`/`directories`/`known_bytes` z manifestem fixture i rozdziela w raporcie pierwszy przebieg (`first_ms`) od mediany ciepłych (`warm_median_ms`). W raporcie sekcja `hypotheses` trzyma cele prototypu (pierwsza mapa 100k ≤1 s, p95 klatki dla 2 000 kafli ≤16,7 ms, wejście-widok ≤100 ms, 1M ≤600 MiB, anulowanie ≤100/≤500 ms) jako hipotezy do porównania, nie zmierzone wyniki.

### Smoke canvas

```powershell
.\target\release\disk-dfs.exe --smoke
```

Osobne okno GPUI renderujące syntetyczny canvas 500, 2 000 lub 5 000 prostokątów (klawisze `1`/`2`/`3` lub przyciski), z odczytem skali DPI, zaznaczaniem klikniętego kafla i powrotem do menu (`Esc`/`Wróć`). Służy do sprawdzenia renderu, zmiany DPI (100/150/200%) i kliknięć bez danych z dysku.

## Moduły

- `src/scan.rs` — protokół skanu aplikacji: generacje `ScanId`, ograniczony kanał zmian z backpressure i terminalem poza pojemnością danych, anulowanie, `ScanData`/`ScanController` oraz `ScanSession` (skan w tle, przyrostowe drzewo).
- `src/layout.rs` — deterministyczny squarified treemap, `Pozostałe` z listą członków, wspólny bufor prostokątów i `LayoutStore` odrzucający nieaktualne klucze.
- `src/filter.rs` — filtry, sumy dopasowań i bazy, pokrycie oraz szczegóły wpisu/luki (bez I/O).
- `src/app.rs` — model aplikacji: źródło i sterowanie skanem, nawigacja i historia, breadcrumb, Eksplorator, otwieranie plików w domyślnej aplikacji (`open_file`/`open_file_with`), czas skanu (`elapsed_text`), filtry, mapa, fokus i klawiatura (testowany bez GPUI).
- `src/ui.rs` — okno GPUI na `AppModel` (zwarty pasek narzędzi, zagnieżdżone kafle, fonty z `assets/fonts`); `src/smoke.rs` — syntetyczny canvas; `src/fixture.rs` + `src/golden.rs` — golden A1 i harness; `src/profile.rs` — pomiary skanu, pamięci i anulowania.
- `src/tree.rs`, `src/tree_scan.rs`, `src/windows.rs` — prototypowy model drzewa, reduktor CLI, enumeracja Win32, `local_drives()` i `open_with_default_app()` (`ShellExecuteW`).
- `assets/fonts/` — osadzone IBM Plex Sans i JetBrains Mono NL (SIL OFL 1.1, licencje w katalogu); `layout.rs` ma obok płaskiego API `compute_nested_layout`/`NestedSnapshot`/`NestedLayoutStore` do zagnieżdżonej mapy.

## Bramki jakości i paczka portable

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\gate.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\package.ps1 -OutputDirectory D:\Kod\AnalizatorDysku-dist\portable-0.1.0
```

`gate.ps1` uruchamia po kolei `cargo fmt --all -- --check`, clippy/test bez feature'ów, clippy/test z `gui`, build debug i release z `gui`; logi każdego kroku i `gate-summary.json` trafiają do `-LogDirectory` (domyślnie nowy katalog w `%TEMP%`). `package.ps1` wymaga nowego/pustego `-OutputDirectory`, wykonuje bramki i składa **wersję portable do wysłania znajomym**:
- `AnalizatorDysku.exe` — pojedynczy plik release (static CRT, dwuklik otwiera okno; można go wysłać bez niczego więcej),
- `AnalizatorDysku-<wersja>-x64-portable.zip` z folderem `AnalizatorDysku-<wersja>-x64/` (`AnalizatorDysku.exe`, `README.txt` z krótką instrukcją, `manifest.json` z wersjami narzędzi, commitem, rozmiarami i SHA-256 oraz `SHA256SUMS.txt`),
- `package-report.json` (SHA-256 ZIP-a i exe), logi bramek w `logs/`.
`-SkipGates` pakuje istniejące buildy; `-GuiDebugTargetDir`/`-GuiReleaseTargetDir` pozwalają wskazać katalogi docelowe.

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
.\bench.ps1 -Scanner .\target\release\disk-dfs.exe -OutputDirectory "$env:TEMP\disk-dfs-run-01"
```

Skrypt tworzy katalog z dwoma syntetycznymi drzewami i zapisuje próbki oraz manifest. Katalog docelowy musi być nowy. Domyślna macierz porównuje 1, 2, 4, 8 workerów oraz domyślną politykę (największa potęga dwójki ≤ 80% rdzeni, np. 16 na 20 wątkach) po rozgrzaniu systemowego cache. Warto wybrać katalog na nośniku, który ma być mierzony.

Build release używa `[profile.release]`: `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "unwind"` (unwind jest potrzebny dla `catch_unwind` w wątkach skanu). Na benchmarku 20 mln plików / 45 697 katalogów / 200 GiB (SATA SSD, 16 wątków): **zimny po restarcie 18,4 s** (przed optymalizacjami 28,6 s), ciepły 0,70–0,74 s, peak RAM ~1,00 GB.
