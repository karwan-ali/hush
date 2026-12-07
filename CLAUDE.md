# Hush

Windows-app i Rust: brusreducering av mikrofonen i realtid, plus inspelning,
transkribering och sammanfattning av möten. Se README.md för detaljer och
filöversikt.

## Versioner och releaser

- **Höj versionen i samma pull request som ändringen**, inte i en egen
  pull request efteråt. Ändra `version` i `Cargo.toml` och paketet `hush` i
  `Cargo.lock`. En egen pull request för versionen skulle kräva ett extra
  Windows-bygge på cirka 11 minuter, eftersom versionen byggs in i exe-filen.
- Patch (x.y.**z**) för rättelser och små ändringar, minor (x.**y**.0) för ny
  funktionalitet.
- `release.yml` publicerar en release när en pull request mergas till `main`
  med en version som saknar tagg. Den bygger inget själv, utan släpper exe-filen
  som `build.yml` redan byggt och testat för pull requesten.
- Pull requests mergas med squash.

## Bygga och testa

- Det mesta av koden (fönster, ljudenheter, tray) kompilerar bara för Windows
  (`#[cfg(windows)]`). `cargo test` på Linux täcker signalbehandling, möten,
  konfiguration och översättningar.
- CI (`build.yml`) bygger Windows-exe-filen och kör testerna på Linux för varje
  pull request. Där kompileras Windows-koden, så kör CI innan merge.
- Alla texter i gränssnittet finns på svenska och engelska i `src/i18n.rs`.

## Repot

- Repot heter `karwan-ali/hush` (tidigare `mic-noise-cancel`). Använd det nya
  namnet för GitHub-API:t.
- Commit-meddelanden och pull requests skrivs på svenska.
