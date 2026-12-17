# Dataflect · Codeyard SQL Manager'dan ayrışma

Tarih: 2026-12-17

## Amaç

Codeyard'ın içindeki Database Manager modülünü editörden çıkarıp tek başına çalışan bir uygulama olarak yaşatmak.
Hedef yalnızca taşımak değil. Taşınan çekirdeğin üzerine büyük veriye uygun, daha gelişmiş bir SQL ve veri yöneticisi kurmak.
Görsel kimlik `docs/marka` içindeki Dataflect marka paketinden gelir.

## Mimari karar

Codeyard SQL manager iki parçadan oluşur. Dataflect ikisini de aynen alır:

| Parça | Codeyard'daki yeri | Dataflect'teki yeri | Boyut |
| --- | --- | --- | --- |
| Arayüz ve iş mantığı (Rust, GPUI) | `crates/app/src/workbench_database_*.rs`, `database_*completion.rs` | `crates/app/src/` (aynı dosya adları) | 188 dosya, ~81 bin satır |
| SQLite çekirdeği | `crates/database`, `crates/sql-format` | `crates/database`, `crates/sql-format` | ~8 bin satır |
| Sunucu sürücüsü (Go: PostgreSQL, MySQL/MariaDB, SQL Server, SQLite) | `extensions/database/driver` | `driver/` | ~29 bin satır + ~24 bin satır test |

Seçilen yol: **Rust + GPUI'de kalmak** (Codeyard'ın yamalı GPUI kopyası `vendor/gpui`).
Başka bir arayüz yığını, mevcut ~55 bin satırlık arayüz kodunu çöpe atıp yeniden yazmak anlamına gelirdi.

Codeyard'da veritabanı sayfası zaten ayrı bir GPUI varlığıydı (`DatabasePage`). Workbench'e bağımlılığı ince:

- `use super::*` ile workbench'ten gelen GPUI ve tema adları,
- birkaç eylem (`OpenDatabaseObject`, `DatabaseFocusNext` …), `Tooltip`, `state_path`,
- kurtarma işleri için bildirim (`Notice`).

Dataflect bu yüzeyi küçük bir kabukla (`crates/app/src/workbench.rs`) karşılıyor. Pencerenin tamamı veritabanı çalışma alanı.

## Taşıma kaydı

| Kalem | Durum | Not |
| --- | --- | --- |
| 188 veritabanı dosyası | Taşındı | Hepsi yerinde. Codeyard orijinallerine aynı ad dönüşümü uygulanıp karşılaştırıldı. Yalnızca aşağıdaki 4 dosya ayrıca uyarlandı. |
| `workbench_database.rs` | Uyarlandı | `impl Workbench` içindeki editör sekmesi kodu kaldırıldı. Yerine `new_database_page` ve komut satırından SQLite açan `open_sqlite` geldi. |
| `workbench_database_postgres_recovery_headless.rs` | Uyarlandı | Codeyard ayar profilleri yok. Zamanlanmış yedekler her zaman etkin. Yapılandırma dizini `settings::config_dir()`. |
| `workbench_database_postgres_profiles.rs` | Uyarlandı | `ext_accounts::profile_key` yerine `fsutil::profile_key`. Anahtar zinciri anahtarı `dataflect-native-{engine}:{id}` olduğu için Codeyard'da kayıtlı parolalar Dataflect'e taşınmaz. |
| `workbench_database_postgres_ssh.rs` | Uyarlandı | SSH takma adları `host` crate'i yerine `ssh_hosts.rs` ile okunuyor. |
| `input`, `picker`, `a11y_controls`, `i18n`, `ui`, `fsutil`, `question`, `compare_logic`, `diagnostics*`, `icon_theme`, `painted`, `fuzzy`, `system_prefs`, `texttools` | Aynen taşındı | Kabuğun ortak bileşenleri. |
| `markdown.rs` | Sadeleştirildi | Editöre bağlı Markdown önizleme paneli ve kod renklendirme çıkarıldı. Notebook'un kullandığı `parse` ve `untrusted_document_view` duruyor. |
| `settings.rs` | Yeniden yazıldı | Codeyard'ın ~1300 satırlık ayar kataloğu yerine yalnızca kullanılan alanlar. |
| `editor.rs` | Yeniden yazıldı | Yalnızca SQL alanının paylaştığı üç eylem (girinti, girinti azalt, yorum). |
| `diagnostics_report::changed_settings` | Yeniden yazıldı | Dataflect'in küçük ayar yapısındaki anahtar, seçim ve sayı ayarlarını varsayılanla karşılaştırıyor. Serbest metin (font yolu) listelenmiyor. |
| `large*.rs`, `image_size.rs` | Bırakıldı | Büyük dosya ve görsel görüntüleyici veritabanı kodunda kullanılmıyor. |
| `host`, `agent` crate'leri | Bırakıldı | Codeyard'ın uzak editör ajanı. Veritabanı tarafına gereken tek parça SSH config okuma. |
| `ext-manifest`, `ext-net`, `ext-ui`, `schema`, `proto`, `theme` | Aynen taşındı | Sırasıyla: aldatıcı metin kontrolü, denetim (audit) HTTPS taşıması, kod tamamlama durumu, şema türleri, karşılaştırma zaman biçimi, tasarım token'ları. |
| Go sürücüsü | Taşındı, Rust'a geçiyor | `scripts/build-driver.sh` ile `target/<profil>/dataflect-database-driver-go` olarak derleniyor. Uygulamanın başlattığı `dataflect-database-driver` artık Rust (`crates/driver`); henüz taşınmamış istekleri Go derlemesine veriyor. Bkz. `2026-12-17-surucu-rust-tasima.md`. |
| Go sürücü testleri | Geçiyor | `go vet` temiz, `go test ./...` geçiyor. Canlı sunucu testleri ortam değişkeni olmadan atlanıyor. Alan ayırıcıları Codeyard'daki hâline döndüğü için sabit özetler de Codeyard'dakiyle aynı. |
| Alt crate testleri | Geçiyor | `database` (72), `sql-format`, `schema`, `proto`, `ext-manifest`, `ext-net`, `ext-ui`, `theme`. Codeyard eklenti belgelerini ve TypeScript SDK'sını karşılaştıran 6 test çıkarıldı, çünkü bu belgeler Dataflect'te yok. |
| Uygulama testleri | Geçiyor | 634 geçti, 0 hata, 17 yok sayıldı (canlı sunucu gerektirenler). Codeyard'ın aynı testleri karşılaştırma için koşturuldu: 495 geçti, 0 hata. Ayrıntı aşağıda. |
| Codeyard eklenti arayüzü (`extensions/database/src`, ~29 bin satır, Wasm) | Taşınmadı | Sorgu kütüphanesi, favoriler, toplu güncelleme, satır formları, tablo görünümleri gibi özellikler içeriyor. Yerleşik modülle özellik karşılaştırması yapılıp eksikler alınmalı. |
| Erişilebilirlik | Bağlandı | `a11y.rs`: AccessKit bağdaştırıcısı pencereye takılıyor, testler ağacı `a11y_snapshot` üzerinden doğruluyor. VoiceOver ile elle denenmedi. |
| Kabukta düşen yetenekler | Eksik | Dil seçimi (`tr.tsv` pakette ama uygulanmıyor), menü çubuğu, ayar dosyası, pencere konumunu hatırlama. |
| Lisanslar | Taşındı | `LICENSE-MIT`, `LICENSE-APACHE`, `THIRD_PARTY_*`. Üçüncü taraf listeleri Dataflect bağımlılıklarına göre yeniden üretilmeli. |
| Codeyard'dan silme | PR açıldı | `doancan/codeyard` #475 (`remove-database-module` dalı). Silinen belgeler `docs/codeyard-arsivi/` altında. |

Biçim uyumluluğu:

- **Özet ve imza alan ayırıcıları Codeyard'daki gibi kaldı** (`codeyard-transfer-*-v1`, `codeyard-native-*-v1`, `codeyard-audit-*` …, Rust ve Go'da 27 dizge).
  Toplu ad değişikliği bunları da çevirmişti. Bu, Rust ile Go sürücüsünün ortak altın değerlerini ve 6 Rust testini bozdu.
  Bu dizgeler kullanıcıya görünmüyor, bir biçimin sürüm etiketi. Değiştirmek, Codeyard'ın ürettiği özetlerle uyumu bozmaktan başka bir şey kazandırmıyor.
  Bunları değiştirmek gerekirse yeni bir biçim sürümü (`dataflect-…-v2`) ve eski sürümü okuyan bir yol gerekir.
- **Dosya adları ve uzantıları değişti** (`.dataflect-connection.json`, `saved.dataflect-queries.json`). Dizinler de farklı (`…/Dataflect/`).
  Dataflect, Codeyard'ın kayıtlarını kendiliğinden bulmaz. İçerik biçimi aynı olduğu için bir içe aktarma adımı basit olur, ama denenmedi.
- Anahtar zincirindeki parolalar taşınmaz (yukarıda `profile_key`). `.cydb` yedek uzantısı değişmedi.

Ad değişiklikleri: ortam değişkenleri `CODEYARD_*` → `DATAFLECT_*`, durum dizini `…/Dataflect/state.db`,
yapılandırma `~/Library/Application Support/Dataflect` (macOS `dirs::config_dir`), sürücü `dataflect-database-driver`.

## Marka

- `crates/theme/design/tokens.json` ve `tokens.light.json` marka paletine göre yeniden yazıldı.
  Koyu tema zemini `#0E0D20`, vurgu `#B396FF`. Açık temada vurgu `#643AF4`, metin `#19153F`.
  `contrast.py` ile her iki temada 103 renk çiftinin hepsi WCAG AA'dan geçiyor. Açık tema, koyu temanın çift listesiyle ayrıca denetlendi.
  `success`, `syntax-string` ve `syntax-number` AA için biraz koyulaştırıldı. `themes/dataflect-{dark,light}.json` aynı paleti taşıyor.
- Başlık çubuğunda marka sembolü (`assets/brand/symbol-{dark,light}.png`) ve "Dataflect" yazısı yer alıyor.
- Tema, sistemin açık/koyu görünümünü izliyor.
- Açık konu: marka Inter ve DM Mono öneriyor ama font dosyaları pakette yok. İkisi de OFL lisanslı.
  Lisans metniyle birlikte `assets/fonts` altına eklenip GPUI'ye kaydedilmeli.

## Doğrulananlar (2026-12-17)

- `cargo build -p dataflect` uyarısız derleniyor. `cargo test --workspace` tamamen geçiyor (Rust 987 test, 0 hata).
- `dataflect --check-database-driver` Go sürücüsüyle gerçek bir uyumluluk el sıkışması yapıyor. Sürücü yerindeyken 0, kaldırılınca 1 dönüyor.
- `DATAFLECT_APPEARANCE=light|dark` ile tema zorlanabiliyor. Açık tema da görsel olarak kontrol edildi.
- macOS'ta pencere açılıyor. Komut satırından verilen SQLite dosyasında nesne ağacı geliyor (2 tablo, 1 görünüm).
  20.000 satırlık `orders` ile 5.000 satırlık `customers` üzerinde join ve group by sorgusu 12 ms'de dört satır döndü.
- Sunucu motorları (PostgreSQL, MySQL, SQL Server) Dataflect içinde henüz canlı sunucuyla denenmedi.

## Test düzeneği

- `qa_workbench_tests.rs`: `fresh`, `globals`, `setup`. Pencere `Workbench::new` ile açılıyor. Geçici dizin `DATAFLECT_QA_TMP`.
- `test_sshd.rs`: yalnızca `skip_missing` kaldı. Codeyard'ın geçici `sshd` düzeneği uzak ajana bağlı olduğu için alınmadı.
- Kabuk, test için Codeyard'ın yan panel yüzeyini taklit ediyor (`Panel`, `Chrome`, `ShowExplorer`, `view_shown` yalnızca `cfg(test)`).
  Dataflect'te yan panel yok, `view_shown` her zaman `false`.
- `Workbench::render` her karede çizilen kontrol kaydını (`a11y_controls::Controls`) sıfırlıyor. Bu olmadan erişilebilirlik ağacı
  eski karelerin kontrollerini de taşıyordu ve 29 test bu yüzden kırılıyordu.
- Çıkarılan testler (Codeyard'ın editör yerleşimine bağlı): `workbench_database_settings_tests.rs` (etkinlik çubuğu ve ayar dosyası),
  `database_catalog_releases_explorer_space…` (dosya gezgini), `markdown_svg_tests.rs` ve `markdown.rs` içindeki 3 önizleme testi.
- Uyarlanan testler: Cmd+Shift+F veri sekmesi yokken bir şey yapmıyor (Codeyard'da dosyalarda aramayı açıyordu).
  Katalog çekmecesi testi pencereyi 520 piksele daraltıyor (Codeyard'da yandaki 260 piksellik gezgin sayfayı zaten daraltıyordu).

## "Daha gelişmiş" ve büyük veri yönü (öneri)

Bu bölüm henüz kod okunarak doğrulanmadı. Izgara ve `Preview` türleri, sürücüdeki `query_cursor.go` ile önizleme sınırları
incelenmeden kesin hüküm verilmemeli. Bilinenler: büyük tablo karşılaştırması sayfa başına en fazla 1.024 satır okuyor (yol haritası belgesi).
Sunucu motorları Go sürücüsünde. Rust tarafında dosya adları Postgres öneki taşıyor (`postgres_driver_sqlserver` gibi), ama modelin
gerçekten Postgres'e bağlı olup olmadığı ayrıca incelenmeli.

Önerilen sıra:

1. **Motor sınırı.** `workbench_database_postgres_driver*` içinde motor başına bir arayüz (trait) çıkarmak.
   Yeni motorlar bu arayüze eklenir.
2. **Yerel analitik motor: DuckDB.** Parquet, CSV, JSON ve S3/HTTP üzerindeki dosyaları sunucu olmadan sorgulamak.
3. **Akışlı sonuçlar.** Sonuç ızgarası tüm sonucu beklemeden sayfa sayfa dolar.
   Milyonlarca satırda sanal kaydırma, sunucu tarafında imleç (cursor) kullanır. Dışa aktarma bellek kullanmadan akar.
4. **Analitik sunucular.** ClickHouse (HTTP arayüzü) ve ardından Snowflake ve BigQuery.
5. **Veri profilleme ve grafik.** Sütun dağılımı, boş oranı, en sık değerler ve sonuçtan hızlı grafik.

## Sonraki adımlar

1. Sürücüyü Rust'a taşımak (`2026-12-17-surucu-rust-tasima.md`). Canlı PostgreSQL, MySQL ve SQL Server denemeleri bu işin
   parçası.
2. Fontlar (Inter, DM Mono) ve macOS `.app` paketi (`docs/marka/06-Desktop/*.icns`).
3. Motor sınırı ve DuckDB.
