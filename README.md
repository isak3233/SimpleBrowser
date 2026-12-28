# SimpleBrowser

Lättviktig hybridwebbläsare i Rust för Windows 11 byggd med Slint 1.19, wry/WebView2 och inbäddad libmpv.

- Mörkt gränssnitt med anpassad Win32-flikrad (drag, Snap Layouts, fönsterknappar)
- Flikmotor med lat WebView2-start (0 WebView2-processer tills en webbflik öppnas)
- Inbyggd annonsblockering (Brave `adblock` i Rust) med sköldknapp per sajt och isolerad kosmetisk filtrering
- Inbyggd Twitch (se nedan): `twitch.tv` öppnas i en egen Rust-vy med inloggning, chatt, sidopanel och egna spelarkontroller
- Historik, adressförslag, bokmärken med bokmärkesrad, nedladdningar (`simple://nedladdningar`), inställningar (`simple://installningar`) och återställning av flikar
- Ett program per datamapp: startas det igen öppnas länken i det fönster som redan är igång
- Inbäddad libmpv-videospelare (`simple://video`) och live-RAM-mätare
- Installationsprogram för användarkontot (`SimpleBrowser-Setup.exe`) utan administratörsrättigheter

## Ladda ner

Hämta [SimpleBrowser-Setup.exe](https://github.com/isak3233/SimpleBrowser/releases/latest/download/SimpleBrowser-Setup.exe) och kör den. Efter det uppdaterar webbläsaren sig själv.

## Förutsättningar & libmpv

- Windows 11 (WebView2 Runtime ingår)
- Rust stable (MSVC) och Visual Studio 2022 Build Tools

Hämta `libmpv-2.dll` till `third_party/mpv/` (kopieras automatiskt bredvid `.exe` vid bygge):

```powershell
.\scripts\fetch-mpv.ps1
```

## Bygg och kör

Bygg via `scripts\build.cmd` (initierar VS 2022 Build Tools-miljön):

```powershell
scripts\build.cmd build --release
scripts\build.cmd test --release
scripts\build.cmd clippy --release --all-targets -- -D warnings
```

Starta webbläsaren:

```powershell
.\target\release\simplebrowser.exe
```

## Installationsprogram (`SimpleBrowser-Setup.exe`)

Bygg ett fristående installationsprogram (med komprimerad `simplebrowser.exe` och `libmpv-2.dll` inpackade):

```powershell
scripts\build-setup.cmd
```

Filen skapas i `target\release\SimpleBrowser-Setup.exe`. Den installerar för aktuellt användarkonto i `%LOCALAPPDATA%\Programs\SimpleBrowser` utan administratörsrättigheter, skapar startmenygenväg (samt valfri skrivbordsgenväg), lägger till en post under **Installerade appar** och registrerar SimpleBrowser som valbar webbläsare i Windows. SimpleBrowser ändrar inte standardwebbläsare automatiskt — använd knappen **Standardwebbläsare** efter installationen eller Windows-inställningarna.

> **Windows SmartScreen:** Programmet är inte kodsignerat med ett certifikat. Windows SmartScreen kan därför visa en varning första gången du kör `SimpleBrowser-Setup.exe` eller `simplebrowser.exe`. Välj **Mer information → Kör ändå** om du själv byggt eller litar på filen.

### Flaggor och slutkoder

| Flagga | Funktion |
|---|---|
| `/S` | Tyst körning utan fönster |
| `/uninstall` | Avinstallera befintlig installation |
| `/D=<mapp>` | Egen installationsmapp (fullständig sökväg) |
| `/noregister` | Hoppa över genvägar och registerposter (t.ex. vid test) |
| `/deletedata` | Radera även användardata (endast tillsammans med `/uninstall /S`) |
| `/update` | Uppdatera en befintlig installation tyst: väntar upp till 60 s på att webbläsaren stängs. Kräver `/D=<mapp>` |
| `/relaunch` | Starta webbläsaren igen med samma flikar när `/update` är klar (även om uppdateringen misslyckas) |

Slutkoder: `0` OK, `1` fel, `2` ogiltiga argument, `3` SimpleBrowser körs, `4` ogiltig mapp, `5` skadad/saknad payload, `6` avbrutet av användaren, `7` en annan installation körs redan.

## Uppdateringar

Den installerade webbläsaren söker efter en ny version på [GitHub](https://github.com/isak3233/SimpleBrowser/releases) strax efter start och sedan var sjätte timme. En nyare version hämtas i bakgrunden, kontrolleras mot utgåvans SHA-256-summa och installeras när du stänger webbläsaren, eller direkt med **Starta om och uppdatera** i menyn. Automatiken stängs av under **Inställningar → Uppdateringar**; knappen **Sök efter uppdateringar** fungerar ändå. Byggen från `target` och kopior utan installationsprogrammet uppdateras inte.

Det som skickas till GitHub är en vanlig HTTPS-förfrågan om senaste utgåvan och, om den är nyare, nedladdningen av installationsfilen. Inga cookies, konton, id:n eller uppgifter om din dator eller version följer med. Programmet kallar sig bara `SimpleBrowser`, och GitHub ser som vid all trafik din IP-adress.

Ny utgåva: höj `version` i `Cargo.toml`, checka in och pusha, kör sedan `scripts\release.ps1` (bygger och visar vad som skulle göras) och `scripts\release.ps1 -Publish -NotesFile <fil>`.

## Twitch

`twitch.tv`, Följer, Bläddra, kategorier, sök och `twitch.tv/<kanal>` visas av en egen modul (`crates/twitch`): video i libmpv med egna spelarkontroller ovanpå videon (och bioläge/helskärm), inloggning via Twitchs vanliga inloggningssida samt chatt över IRC/Helix med Twitch-, 7TV- och BTTV-emotes. Klipp, gamla sändningar, kontoinställningar m.m. öppnas som vanlig webbsida, och knappen "Öppna som webbsida" växlar en kanal till Chromium.

Samma kanal i 720p60 med chatt: ca 106 MB (privat arbetsminne) mot ca 780–790 MB som webbsida i samma webbläsare.

Begränsningar: Twitchs egna annonser i sändningen spelas. Sändningsströmmen använder Twitchs inofficiella webb-API, som kan ändras utan förvarning.

Vid uppspelning utan inloggning skickar spelaren ett enhets-id till Twitch som är detsamma för hela installationen och byts först när du rensar cookies.

Twitch och Twitch-loggan är varumärken som tillhör Twitch Interactive, Inc.; SimpleBrowser är inte kopplat till eller godkänt av Twitch.

### Inloggad uppspelning, kanalpoäng och följ

Efter "Logga in" (eller "Koppla uppspelning" i inställningarna) används även webbsessionen från twitch.tv. Då gäller:

- **Uppspelning** sker som ditt konto. Vad Twitch då tillåter (t.ex. prenumeration, Turbo och kvaliteter över 1080p) bestämmer Twitch; annonser kringgås inte.
- **Följ/Följer** på kanalsidan ändrar direkt. Ctrl-, mitten- och högerklick öppnar fortfarande webbsidan.
- **Kanalpoäng** visas bredvid chattens status. Bonusen hämtas automatiskt (kan stängas av i inställningarna; då visas "Hämta bonus").
- **Tittartid** rapporteras en gång per spelad minut, bara för sändningar som faktiskt spelas i en flik här, och för högst två kanaler samtidigt. Pausade och avslutade sändningar räknas inte; ljudet får vara av.

Risker att känna till:

- Allt detta är inofficiellt. Twitch kan när som helst ändra eller stoppa det, och användning utanför den egna webbplatsen sker på egen risk för kontot.
- Webbsessionens token ger full tillgång till kontot. Den sparas bara krypterad med Windows DPAPI, skickas bara till Twitch och glöms vid utloggning.
- För att följa eller hämta bonus krävs ett intyg som twitch.tv skapar med skript. Appen laddar då en dold, tystad sida ur din webbprofil i högst 30 sekunder, vilket tillfälligt tar ungefär 400 MB arbetsminne. Misslyckas det görs inget nytt automatiskt försök på 15 minuter.

## Kortkommandon

| Kortkommando | Funktion |
|---|---|
| `Ctrl+T` | Ny flik (fokuserar adressfältet) |
| `Ctrl+W` | Stäng aktiv flik (öppnar ny flik om det var sista) |
| `Ctrl+Shift+T` | Öppna senast stängda flik |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Nästa / föregående flik |
| `Ctrl+1`–`Ctrl+8` / `Ctrl+9` | Hoppa till flik 1–8 / sista fliken |
| `Ctrl+L` / `F6` / `Alt+D` | Fokusera och markera adressfältet |
| `Esc` | Återställ aktuell URL och lämna adressfältet |
| `F5` / `Ctrl+R` | Ladda om flik |
| `Ctrl+M` | Tysta / slå på ljudet i fliken (eller klicka på högtalaren i fliken) |
| `Ctrl`+klick / mittenklick / högerklick på en länk | Öppna i ny bakgrundsflik (även på SimpleBrowsers egna sidor) |
| `Alt+Vänster` / `Alt+Höger` | Bakåt / framåt |
| `F11` | Växla helskärm |
| `Ctrl+D` | Lägg till / ändra bokmärke |
| `Ctrl+H` | Historik |
| `Ctrl+J` | Nedladdningar |
| `Ctrl+,` | Inställningar |
| `Ctrl+Shift+O` | Bokmärken |
| `Ctrl+Shift+B` | Visa/dölj bokmärkesraden |

## Miljövariabler

| Variabel | Beskrivning |
|---|---|
| `SIMPLEBROWSER_RENDERER` | Slint-renderare: `software` (standard) eller `skia` |
| `SIMPLEBROWSER_WINDOW_POS` | Initial fönsterposition i fysiska px, t.ex. `2560,139` |
| `SIMPLEBROWSER_WINDOW_SIZE` | Initial fönsterstorlek i fysiska px, t.ex. `950,1000` |
| `SIMPLEBROWSER_MUTE` | `1` tystar ljud i både WebView2 och libmpv |
| `SIMPLEBROWSER_NO_ACTIVATE` | `1` förhindrar att fönstret tar fokus vid start/styrning |
| `SIMPLEBROWSER_ADBLOCK` | `off` inaktiverar inbyggd annonsblockering (påslagen som standard) |
| `SIMPLEBROWSER_ADBLOCK_LIST_BASE_URL` | Testöverstyrning av bas-URL (endast HTTPS) för nedladdning av filterlistor |
| `SIMPLEBROWSER_DATA_DIR` | Egen datakatalog för WebView2-profil, annonslistor och loggar |
| `SIMPLEBROWSER_SUSPEND_SECS` | Sekunder innan dolda tysta webbflikar pausas (standard `300`) |
| `SIMPLEBROWSER_RAM_LOG` | `1` skriver RAM-mätning varje sekund till `ram.log` |
| `SIMPLEBROWSER_MPV_OPTS` | Extra libmpv-flaggor (`nyckel=värde;...`) |
| `SIMPLEBROWSER_SCRIPT` | Semikolonseparerat testskript (`open`, `newtab`, `navigate`, `activate`, `close`, `fullscreen`, `wait`, `dump`, `quit` m.fl.) |
| `SIMPLEBROWSER_SCRIPT_LOG` | Fil för JSON-utdata från `dump` i testskript |

## Annonsblockering

SimpleBrowser har inbyggd annons- och spårningsblockering (påslagen som standard, kan stängas av med `SIMPLEBROWSER_ADBLOCK=off`) baserad på Rust-craten [`adblock`](https://github.com/brave/adblock-rust) (MPL-2.0):

- **Hur det fungerar:** Filterlistor hämtas automatiskt via HTTPS (WinHTTP med certifikatvalidering, 20 MB-gräns och ETag/If-Modified-Since) i en bakgrundstråd vid första start och uppdateras utifrån respektive listas `Expires` (minst 1 dygn, kontrolleras vid start och var 12:e timme). Listorna kompileras off-UI-tråd till en versionsnycklad cache (`<data_dir>/adblock/engine.cache`). Motorn laddas bara medan minst en webbflik är öppen (~4 ms) och släpps helt när sista webbfliken stängs.
- **Nätverk & kosmetik:** Blockerar nätverksanrop (inkl. iframes/workers via WebView2 source kinds, `$popup`-regler och inbyggda tomma `$redirect`-resurser) med CORS-säkra svar. Kosmetisk döljning (sajt-specifik + generisk klass/id-döljning) körs i en isolerad CDP-värld (`sb_cosmetic_world`) utan att exponera några värdobjekt eller IPC-funktioner för webbsidan.
- **Scriptlets (`##+js(...)`):** Egna MIT-licensierade scriptlets (`set-constant`, `json-prune`, `json-prune-fetch-response`, `json-prune-xhr-response`, `nano-setTimeout-booster`, `no-setTimeout-if`, `abort-on-property-read`, `abort-current-script` samt behörighetsstyrda `trusted-*` för uBlock Origin-listorna och SimpleBrowsers egen lista) injiceras i sidans main world före sidans egna skript via `AddScriptToExecuteOnDocumentCreated` endast på sajter med matchande regler, med respekt för paus per sajt.
- **Per-sajt-växling:** Sköldknappen i verktygsraden visar antal blockerade anrop (upp till `99+`) och pausar/aktiverar blockering för aktuell huvuddomän (`<data_dir>/adblock/disabled-sites.txt`).
- **Begränsningar:** WebView2 skickar inte alltid WebSocket-uppgraderingar genom `WebResourceRequested`, så `$websocket`-regler har begränsad täckning. YouTube-regler som kräver ännu ej implementerade avancerade scriptlets kan fortfarande variera över tid.

### Filterlistor och licenser

Listorna hämtas direkt från sina officiella källor vid körning (inga tredjepartslistor checkas in i repot):

| Lista | Källa | Licens |
|---|---|---|
| EasyList | `https://easylist.to/easylist/easylist.txt` | GPLv3 / CC BY-SA 3.0 |
| EasyPrivacy | `https://easylist.to/easylist/easyprivacy.txt` | GPLv3 / CC BY-SA 3.0 |
| Frellwit's Swedish Filter | `https://raw.githubusercontent.com/lassekongo83/Frellwits-filter-lists/master/Frellwits-Swedish-Filter.txt` | GPLv3 |
| uBlock filters | `https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters.txt` | GPLv3 |
| uBlock filters – Unbreak | `https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/unbreak.txt` | GPLv3 |
| uBlock filters – Quick fixes | `https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/quick-fixes.txt` | GPLv3 |
| SimpleBrowser-finjustering | `crates/app/assets/simplebrowser-filters.txt` | Samma som SimpleBrowser |

## Val av renderare

SimpleBrowser använder Slints **`software`**-renderare som standard för UI-skalet (webbsidor och video GPU-accelereras fortfarande i WebView2 respektive libmpv). I mätningar under utvecklingen sparade detta ~50 MB PWS, ~218 MB Commit och ~120–142 MB VRAM och gav lägre CPU-last jämfört med Skia.

Vid behov kan Skia aktiveras via miljövariabel:

```powershell
$env:SIMPLEBROWSER_RENDERER = "skia"
.\target\release\simplebrowser.exe
```

## Licens

SimpleBrowsers egen källkod har [MIT-licens](LICENSE). Slint, libmpv och andra delar har egna licenser, och de färdiga programfilerna sprids därför som helhet enligt GPL-3.0. Se [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)
