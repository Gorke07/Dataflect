# Veritabanı sürücüsünü Go'dan Rust'a taşıma

Tarih: 2026-12-17

**Durum (2026-12-18): taşıma bitti.** Go programı, `driver/` klasörü ve `scripts/build-driver.sh` silindi. Uygulamanın
başlattığı `dataflect-database-driver` yalnız Rust. Aşağıdaki adımlar taşıma sırasında yazıldı; "hâlâ Go'da" diyen
cümleler o günün durumunu anlatıyor. Bugünkü doğrulama düzeni "Go'dan sonra testler" bölümünde.

## Neden

Dataflect'in sunucu veritabanı işlemleri `driver/` altındaki Go programında (`dataflect-database-driver`). Bu program
Codeyard'dan geldi: yaklaşık 29 bin satır kod ve 24 bin satır test. Uygulamanın geri kalanı Rust. Hedef, Go
bağımlılığını tamamen kaldırmak: tek bir dil, tek bir derleme ve tek bir lisans listesi.

## Kapsam

- Uygulamayla sürücü arasındaki sözleşme değişmiyor. Yani:
  - Komut satırı: `--capabilities` ve `--native-protocol=32 <işlem>`.
  - stdin'den tek bir JSON istek, stdout'a protokol başlığı ve tek bir JSON yanıt.
  - Kod tarafında `DATAFLECT_SQL_SCRIPT_STARTED` işareti ve çıkış kodları.
  - İptal: önce SIGTERM, ardından süreç grubuna SIGKILL.
- Uygulama tarafında (`crates/app`) değişiklik yok.
- Biçim etiketleri (`codeyard-…-v1` alan ayırıcıları) ve değerlerin metne dökümü bayt bayt aynı kalacak. İnceleme
  özetleri bu metinleri hash'liyor; tek bir farklı karakter onayı bozar.
- Kullanıcıya görünen hata metinleri aynı kalacak, çünkü çevirileri `tr.tsv`'de bu metinlere bağlı.

## Yaklaşım: kademeli geçiş

- `crates/driver` paketi, adı `dataflect-database-driver` olan bir Rust programı üretiyor. Uygulama bu programı
  başlatıyor.
- Rust'ta henüz yazılmamış bir işlemde Rust programı kendini Go derlemesiyle değiştiriyor. Go derlemesinin adı
  `dataflect-database-driver-go`, `scripts/build-driver.sh` ile derleniyor. Unix'te bu bir `exec`: aynı süreç
  numarası, aynı stdin ve stdout, aynı sinyaller. Uygulama farkı görmüyor.
- Her aşamada uygulama tam çalışır durumda kalıyor. Go derlemesi ancak bütün işlemler taşındığında silinecek.

Başka seçenekler de vardı. Biri, sürücüyü uygulamanın içine almak (ayrı süreç olmadan). Sözleşme, iptal ve
yetki sınırı ayrı sürece göre kurulduğu için bu bir yeniden tasarım olurdu; taşımayla birlikte yapılmıyor. Diğeri,
her şeyi bir seferde yazıp sonra değiştirmek. 29 bin satırı bir seferde değiştirmek, hatanın nereden geldiğini
bulmayı imkânsız kılıyor.

## Sıra kuralı

Uygulama protokol başlığını okumadan isteği yazmıyor. Rust sürücüsü bu yüzden başlığı stdin'i okumadan önce yazıyor.
İsteği okuduktan sonra Go'ya devretmesi gerekirse Go'nun kendi başlığını atıp gerisini aynen iletiyor.
`tests/common` da sürücüleri bu sırayla çalıştırıyor: önce ilk satır, sonra istek. İlk sürümde başlık isteği
okuduktan sonra yazılıyordu; `--check-database-driver` bu yüzden zaman aşımına düşüyordu. Bu sıra artık testle
korunuyor.

## Açık riskler

- **Windows: derlendi, çalıştırılmadı.** Windows parçaları Go'daki kurallarla Rust'a taşındı ve
  `x86_64-pc-windows-gnu` hedefine derleniyor; hiçbiri bir Windows makinesinde çalıştırılmadı:
  - makine politikası (`ProgramData\Dataflect\database-policy.json`, kökten itibaren her düzeyde ACL denetimi; okunamayan
    ya da güvenilmeyen her durumda yazma kapalı),
  - SSH (`System32\OpenSSH\ssh.exe`, kapanınca süreç ağacını öldüren Job Object, `CREATE_NO_WINDOW`),
  - iptal olayı (`DATAFLECT_DATABASE_RECOVERY_CANCEL_EVENT`, `Local\Dataflect.DatabaseRecovery.<32 hex>`, onay satırı),
  - yedek ve geri yükleme araçları (Program Files altında, yalnız yöneticilerin ya da TrustedInstaller'ın
    değiştirebildiği `.exe`, `pg_dump`/`pg_restore` sürüm eşleşmesi, zorunlu açık CA),
  - geçici dizinler (`%LOCALAPPDATA%\Dataflect-recovery-v1`, korumalı DACL, kira dosyasıyla süpürme),
  - `timestamptz` için yerel saat dilimi (`GetDynamicTimeZoneInformation`).
  İlk Windows derlemesinden önce bunlar bir Windows makinesinde denenmeli.
- **Bağımlılık denetimi.** `cargo-deny` bu makinede kurulu değil. Lisanslar `THIRD_PARTY_CRATES.md` üzerinden elle
  tarandı (820 crate'in hepsi izinli). Yasaklı sürüm ve güvenlik duyurusu denetimi yapılmadı.
- **SCRAM kanal bağlama.** Rust tarafı bunu sunmuyor; pgx sunucu isterse kullanıyor. Parola doğrulaması doğrulanmış TLS
  oturumunun içinde kalıyor. Kanal bağlamayı zorunlu tutan bir sunucuda ise iki sürücü farklı davranır.
- **Sistem kök sertifikaları.** Go macOS'ta Security.framework ile doğruluyor. Rust `rustls-native-certs` ile
  anahtarlıktaki kökleri okuyup webpki ile doğruluyor. Kurumsal bir kökte ya da kısıtlı bir güven ayarında sonuç
  farklı olabilir.

## Doğrulama (taşıma sırasında)

- `crates/driver/tests/differential.rs`: aynı istek iki sürücüye de gönderiliyor; stdout ve çıkış kodu aynı
  olmalı. Go derlemesi bulunmazsa testler görünür bir satırla atlanıyor. `DATAFLECT_REQUIRE_GO_DRIVER=1` ise
  bu durumda testler başarısız oluyor.
- Canlı motor testleri, makinedeki Homebrew PostgreSQL, MySQL ve MariaDB ile geçici kümeler kurarak yapılacak.
  SQL Server için bir container gerekiyor.
- Go testleri (24 bin satır) davranış tanımı olarak okunacak; her işlem taşınırken ilgili Go testleri Rust'a
  çevrilecek.
- `DATAFLECT_DRIVER_NO_DELEGATION=1` Go'ya devri kapatıyor. Testler bu sayede yanıtın gerçekten Rust kodundan
  geldiğini doğruluyor. Uygulama sürücüyü temizlenmiş bir ortamla başlattığı için bu değişkeni hiçbir zaman
  ayarlamıyor.
- Uygulamanın 634 testi sahte bir sürücüyle çalışıyor. Bu yüzden yanlış bir sürücüyle de geçerler; tek başlarına
  doğrulama sayılmazlar.

## Sıra

1. El sıkışma (`--capabilities`), Go'ya devir ve karşılaştırma testi düzeneği. **Bitti.**
2. PostgreSQL bağlantısı ve `verify-profile`. **Kısmen bitti:** TLS (sistem kökleri ve özel CA) ile doğrudan
   bağlantı Rust'ta; istemci sertifikası ve SSH atlama sunucusu hâlâ Go'da. `crates/driver/tests/live_postgres.rs`
   geçici bir küme kuruyor. Doğru, yanlış ve boş parola, olmayan veritabanı, sertifikayla eşleşmeyen ad, yanlış CA,
   CA'sız bağlantı, CRLF satır sonlu, iki sertifikalı ve CA olmayan sertifika içeren CA paketleri, TLS'siz sunucu ve
   kapalı port durumlarında iki sürücünün aynı yanıtı verdiğini doğruluyor. Sunucu günlüğünde kopan bağlantı
   olmadığını da denetliyor. `tests/differential.rs` yanıt vermeyen bir sunucuda zaman aşımını ve SIGTERM ile
   iptali hem yanıt hem süre olarak (en fazla 1,5 sn fark) Go ile karşılaştırıyor; SIGTERM'in Go'ya devredilen bir
   isteğe ulaştığını da denetliyor.
3. PostgreSQL okuma: `objects`, `open-object`, `query`, `native-schema-names`, `native-schema-snapshot`,
   `native-data-snapshot`. **Bitti** (salt okunur, doğrudan TLS bağlantı için). Bu adımın listesinde olmayan diğer
   okuma işlemleri ( `columns`, `indexes`, `triggers`,
   `constraints`, `definition`, `count-rows`, `session-activity` ve benzerleri) hâlâ Go'da. **Ayrıntı:** imleçsiz ve parametresiz `query`, `objects` ve `open-object` (salt okunur,
   doğrudan TLS) Rust'ta. İmleçli (`cursor`/`sql_span`), parametreli ya da `{{ad}}` içeren sorgular ve eski
   `filters`/`sorts`/`page` alanlarıyla gelen `open-object` istekleri hâlâ Go'ya gidiyor.
   - **Nesneler ve açma** (`browse.rs`). `objects` Go gibi en fazla 1000 nesne döndürüyor, fazlası için
     `more_objects`. `open-object` önce `browse` ayarlarını bağlanmadan denetliyor; sonra salt okunur bir işlemde
     nesnenin aynı şema, ad ve türle hâlâ listede olduğunu doğruluyor; sütunları ve birincil anahtarı okuyup Go ile aynı
     `SELECT`'i kuruyor (filtre ve arama `strpos(lower(...))`, sıralamadan sonra birincil anahtar, 50 satırlık sayfa).
     Filtre değerleri Go'daki gibi metin parametresi olarak gidiyor; bunun için yama parametre de alıyor.
   - **Canlı karşılaştırma:** boş veritabanı, iki kullanıcı (yetkili ve kısıtlı), 1000'den fazla nesne; tablo, görünüm,
     materialized view, bölümlenmiş tablo, sütunsuz tablo, 33 sütunlu tablo, tuhaf adlar; sayfalar, filtreler,
     sıralamalar, arama ve bunların birleşimi; yanlış tür, olmayan ya da görünmeyen nesne, geçersiz ayarlar ve ilk
     sayfadan sonra hata veren bir görünüm. Hepsinde yanıt Go ile bayt bayt aynı. Go'nun
     `TestRemoteBrowseBindsLiteralFiltersAndUsesCompositePrimaryKeyTieBreak` ve
     `TestRemoteBrowseRejectsInvalidSettingsBeforeConnecting` testleri Rust'a çevrildi.
   - **Değerler.** pgx'in database/sql sürücüsü 13 tip için ikili sonuç istiyor (pgx v5.13 `stdlib/sql.go`,
     `databaseSQLResultFormats`), geri kalanını PostgreSQL'in metni olarak veriyor. Bunlardan yedisi (bool, bytea,
     float4, float8, date, timestamp, timestamptz) Go'da PostgreSQL metninden farklı yazılıyor. Rust bu yedisini ikili
     okuyup Go gibi yazıyor (`values.rs`), gerisini metin olarak alıyor. tokio-postgres sütun başına biçim
     seçtirmediği için `vendor/tokio-postgres` altına küçük bir yamayla alındı (`PATCH.md`).
   - **Sorgu denetimi.** `checkReadQuery`'nin PostgreSQL çalışma alanı kolu `sql_check.rs`'e taşındı.
   - **Go testleri.** `TestFormatValuePrintsFloatsInPlainNotation`, `TestBoundedTextCutsOnACharacterBoundary` ve
     `TestPostgresReadQueriesAcceptDialectQuoting` Rust'a çevrildi.
   - **Canlı karşılaştırma** (`live_postgres.rs`): yaklaşık 70 ifadelik tip kataloğu (sınır tarihleri, MÖ ve 5 basamaklı
     yıllar, sonsuzluklar, NaN, -0, uzun ve geçersiz UTF-8 metin, `<>&`, U+2028, kontrol karakterleri); aynı katalog
     `SQL, DMY`, `iso_8601`, America/New_York ve `extra_float_digits = 0` ayarlı bir veritabanında; enum, domain,
     composite, enum dizisi ve satır tipi; beş saat diliminde (yaz saati, yarım ve çeyrek saatli dilimler, 1883 ve
     2300) `timestamptz`; 32'den fazla sütun, 200'den fazla satır, 3 MiB bütçesi, boş sonuç; izinli deyim türleri;
     sözdizimi, yetki, sıfıra bölme, önizleme dolduktan sonraki satır hatası, yazma ve `INTO` reddi, NUL baytlı SQL.
     Hepsinde yanıt (geçen süre hariç) Go ile bayt bayt aynı. SIGTERM ile iptalde iki sürücü de sunucuya iptal
     isteği gönderiyor; bu sunucu günlüğünden denetleniyor.
   - **Şema adları ve şema anlık görüntüsü** (`schema.rs`). `native-schema-names` ve `native-schema-snapshot` de
     Rust'ta: sütunlar, yabancı anahtarlar, SHA-256 ile özetlenen tanımlar (nesne, kısıt, indeks, tetikleyici),
     görünmeyen tabloya giden yabancı anahtarlar için `limitations`, migration kanıtları (`migration_append`,
     `migration_indexes`, `migration_relation_names`) ve 2 MiB / 25 000 kayıt sınırları. SQL metinleri Go
     sabitlerinden üretildi (`catalog_sql.rs`); kanıt özetleri Go'nun JSON kodlamasıyla aynı baytlar üzerinden
     hesaplanıyor. Canlı testte iki kullanıcıyla altı ad alanının anlık görüntüsü, eksik ya da kullanılamayan ad
     alanları ve 1000'den fazla tablo Go ile bayt bayt aynı.
   - **Veri anlık görüntüsü** (`data.rs`). `native-data-snapshot`: tabloyu kilitliyor, görünürlüğünü, satır
     güvenliğini ve kalıtımı denetliyor; birincil anahtarı ve sütun türlerini okuyor; en fazla 10 000 satırı hücre
     özetleri, satır revizyonları ve 32 MiB / 128 MiB / 1 MiB sınırlarıyla döndürüyor; tablo düzeni özetini ve
     silmenin desteklenip desteklenmediğini hesaplıyor. Değerler pgx'in database/sql'e verdiği tiplerle aynı yorumlanıyor
     (`float4` `float64`'e genişletiliyor, tamsayılar `int64`, `numeric` metin). Go hatası olarak `context` bittiğinde her
     hata `cancelled`, bağlantı hatası `target_unavailable`. Canlı testte desteklenen her tür, NULL'lar, iki kullanıcı,
     cascade içeren yabancı anahtar ve 17 ret durumu (anahtarsız, float ya da ifade anahtarı, `inet`, `char(n)`
     (`bpchar`), NaN, sonsuz, 1 MiB'lık hücre, 10 001 satır, 130 sütun, 32 MiB'ı aşan yanıt, bölümlenmiş tablo, RLS,
     görünmeyen ya da yanlış türde nesne) Go ile bayt bayt aynı. Go'nun iki birim testi Rust'a çevrildi.
   - **Nesne arama** (`browse.rs`). `lookup-object` ve `search-objects` (sayfa 100, imleçle devam). Go'nun
     `validCatalogIdentifier` denetimi Unicode `Cc`/`Cf`/`Zl`/`Zp` tablolarına bakıyor; Rust'taki tablo, sürücüyü derleyen
     Go sürümünün (1.27, Unicode 17.0.0) tablolarından üretildi. Go ya da Unicode sürümü değişirse yeniden üretilmeli. Canlı testte Türkçe adlar, büyük-küçük
     harf, imleçler, şema süzgeci, 1024 baytlık sınır, NUL ve yetkisiz kullanıcı Go ile bayt bayt aynı.
   - **Sorgu planı** (`postgres.rs`, `sql_check.rs`). `explain`: sorgu önizlemesiyle aynı yol; Go'nun "single" kontrolü
     (tek ifade, `INSERT`/`UPDATE`/`DELETE`/`MERGE` ve `FOR SHARE` yok, yalnızca `SELECT` ya da `WITH`), `EXPLAIN` öneki,
     200 satır ve bayt sınırı yok. Go'nun `TestExplainSQLGuard` testinin PostgreSQL durumları Rust'a çevrildi; canlı testte
     planlar ve 22 ret ya da sınır durumu Go ile bayt bayt aynı.
   - **SQL kataloğu** (`sql_catalog.rs`). `sql-catalog`: SQL düzenleyicinin tamamlama listesi; seçili ilişkinin
     sütunları önce, 4096 sütun, 1000 tablo ve 256 KiB sınırıyla, 2 saniyelik bütçe. Canlı testte Türkçe adlar, geçersiz
     adlar (sıfır genişlikli boşluk, satır ayırıcı), sütun yetkisi, sınırlar ve seçili ilişki Go ile bayt bayt aynı.
   - **Tablo yapısı ve ilişkiler** (`structure.rs`, `schema.rs`). `relation-structure`: sütunlar, kısıtlar, indeks
     parçaları ve görünüm tanımı; her bölüm 200 satır ve 256 KiB, metinler 4 KiB (görünüm 16 KiB) sınırıyla.
     `object-relationships`: seçili ilişki ve yabancı anahtarlarla bağlı tablolar; 1000 eşleme ve 256 KiB sınırı. İkisi
     de Go'daki gibi nesnenin hâlâ listede aynı türle göründüğünü önce denetliyor (`requireVisibleCatalogObject`).
     Canlı testte kimlik ve üretilmiş sütun, dışlama kısıtı, kısmi ifade indeksi, uzun varsayılan, materialized view,
     250 kısıtlı tablo, 1080 eşlemeli tablo, yetkisiz kullanıcı ve yanlış tür Go ile bayt bayt aynı.
   - **Oturum etkinliği** (`postgres.rs`). `session-activity` ve `native-postgres-session-activity`: aynı kullanıcının
     aynı veritabanındaki diğer oturumları, ikincisi engelleyen oturumlarla; 100 satır. Canlı testte kilit bekleyen
     oturum ve engelleyicisi Go ile aynı (oturum yaşı iki çalıştırma arasında ilerlediği için yalnızca var ya da yok
     olarak karşılaştırılıyor).
   - **Sorgu tanısı** (`diagnosis.rs`, `parameters.rs`). `diagnose-query`: düzenleyicideki ifade salt okunur bir
     işlemde yalnızca hazırlanıyor (Parse ve Describe), hiç çalıştırılmıyor. `{{ad}}` parametreleri `$N` ile
     değiştiriliyor ve konumlar düzenleyicinin UTF-8 bayt konumuna geri çevriliyor. Kapanmamış yorum, dolar tırnağı ya
     da tırnak `syntax`, diğer retler `unsupported`. Go bu isteği katı çözüyor (tekrarlanan anahtar ve `null` yok); Rust
     aynı denetimi yapıp uymayan isteği Go'ya bırakıyor. Canlı testte 33 ifade iki kullanıcıyla, bağlantı hataları ve
     katı çözme durumları Go ile bayt bayt aynı. Not: iki sürücü de bağlanırken `standard_conforming_strings=on`
     istediği için Go'daki "unsupported" dalına pratikte hiç düşülmüyor.
   - **Parametreli sorgu ve imleçteki ifade** (`parameters.rs`, `spans.rs`). `query` artık `{{ad}}` değerleriyle
     (`text`, `integer`, `real`, `boolean`, `null`) ve `sql_cursor`/`sql_span` ile de Rust'ta; `explain` imleçsiz
     parametrelerle. Değerler pgx'in Go dizelerinde yaptığı gibi metin biçiminde gidiyor; tamsayı, ondalık ve mantıksal
     değerler Go'nun ayrıştırdığı değerin metni olarak gönderiliyor ve sunucu aynı değeri okuyor. NULL için vendored
     tokio-postgres'e ikinci küçük bir fonksiyon eklendi (`PATCH.md`). Değeri verilmemiş adlar `required_parameters`
     olarak dönüyor. Canlı testte her tür, sınırlar, hatalı değerler, imleç ve span durumları Go ile bayt bayt aynı.
     Go'da imleçli `explain` ifadenin kendisini çalıştırıyor; uygulama bunu hiç istemediği için Go'ya bırakıldı.
   - **Betik çalıştırma** (`script.rs`). `native-query-script`: en çok 8 ifade, tekrarlanabilir okumalı salt okunur
     tek işlemde; önce hepsi hazırlanıyor, sonra sırayla çalışıyor. İfade başına 1 MiB, satır sınırı 50/200/500/1000,
     zaman sınırı 1–90 saniye. Değeri verilmemiş adlar `required_parameters`; hata kodu ve ifade numarası
     `query_script_issue`. `DATAFLECT_SQL_SCRIPT_PROGRESS=1` ile hazırlık bitince stderr'e başlama satırı yazılıyor.
     Go bu isteği her düzeyde katı çözüyor; Rust aynı denetimi yapıp uymayanı Go'ya bırakıyor. Canlı testte sonuçlar,
     sınırlar, hatalı parametreler, desteklenmeyen ifadeler, bağlantı hataları, SIGTERM (ifade numarasıyla) ve ilerleme
     satırı Go ile aynı.
   - **Bilinçli fark: şema işlemlerinde hata metni.** Bu iki işlem Go'da "native read" değil; hata `{"error": metin}`
     olarak dönüyor. Uygulama boş olmayan her metni aynı şekilde "reddedildi" sayıyor (`parse_response`). Rust, Go'nun
     kendi yazdığı metinleri ve sunucu hatalarını (`ERROR: … (SQLSTATE …)`) aynen üretiyor; bağlantı hatası, zaman aşımı
     ve iptal metinleri ise genel.
   - **Bilinçli fark: istemci kodlaması.** tokio-postgres `client_encoding=UTF8` istiyor, pgx hiçbir şey istemiyor.
     UTF-8 olmayan (ör. LATIN1) bir veritabanında Go ASCII dışı metni `�` olarak gösterirken Rust doğru gösteriyor.
     Test bu farkı sabitliyor. `SQL_ASCII` bir veritabanında Go geçersiz UTF-8 yapı metnini `truncated: true` işaretliyor
     ve geçersiz adları reddediyor; Rust kayıplı çevirip ikisini de yapmıyor. Bu da aynı farkın parçası. Bu fark ileride özet (digest) karşılaştıran işlemlerde de dikkate alınmalı: inceleme
     ve uygulama farklı sürücülere düşerse özetler tutmayabilir.
   - **Veri tarama ve yoklama** (`data_scan.rs`). `native-data-scan` tabloyu birincil anahtar sırasıyla sayfa sayfa
     okuyor: ilk sayfa en büyük anahtarı (`through`), sütun şeklini (`shape`) ve düzen sürümünü veriyor; sonraki
     sayfalar `after`/`through`/`shape` ile geliyor ve şekil değiştiyse `stale` dönüyor. Anahtar yalnızca
     `smallint`/`integer`/`bigint`/`uuid` sütunlarından ve varsayılan artan btree birincil dizinden oluşabiliyor. UUID
     parçası metin parametresi olarak gidip sütunda `uuid`'e çevriliyor, böylece dizin kullanılıyor.
     `native-data-probe` istenen anahtarların güncel satır sürümünü istek sırasıyla veriyor; olmayan satır `null`.
     Anlık görüntü ile aynı satır yürüyüşünü (`data::walk`) paylaşıyor. Go'nun gevşek çözdüğü istekler (ör. `null`
     alan, eksik imleç) Go'ya bırakılıyor.
   - **Dışa aktarma** (`export.rs`). `native-export-csv` ve `native-export-jsonl` bir sorguyu (parametreleriyle) ya
     da bir ilişkiyi (ızgaranın süzgeç, sıralama ve aramasıyla, sayfasız) okuyor ve stdout'a çerçeveli yazıyor:
     `CYDBEXP1`, en çok 64 KiB'lık uzunluk önekli çerçeveler, sıfır uzunluk ve satır sayısı. Hata yalnızca çıkış kodu
     1 ve sondaki sayının yokluğu; Go hiçbir ileti yazmıyor. Çerçeve sınırlarının anlamı yok (Go tamponu nerede
     boşaltırsa orada), test dosyanın kendisini ve sayıyı karşılaştırıyor. Değerler pgx'in database/sql değerleri
     olarak yazılıyor: tamsayılar sayı, `float4` genişletilmiş `float64`, `date`/`timestamp` UTC, `timestamptz` yerel
     dilimde, json/jsonb/xml metin, gerisi PostgreSQL'in metni. CSV elektronik tablo korumalı (`'=` öneki), `\r`
     içeren hücre Go'nun `strconv.Quote` biçiminde; bunun için Go 1.27'nin `IsPrint` tablosu `go_text.rs`'e döküldü.
     `check-row-edits` Go'da yalnızca MySQL; MySQL diliminde.
4. PostgreSQL yazma ve inceleme: `apply`, `plan`, `native-sql-write-*`, `native-migration-*`, içe ve dışa aktarma,
   yedek alma ve geri yükleme.
   - **Yönetilen yazma politikası** (`policy.rs`). Makine politikası (macOS'ta `/Library/Application
     Support/Dataflect/database-policy.json`, Linux'ta `/etc/dataflect/…`) kökten başlayarak bağlantı izlemeden
     açılıyor; her adım root'a ait, grup ve başkaları yazamıyor, macOS'ta ACL'de yalnızca reddeden girdiler var.
     `DATAFLECT_DATABASE_POLICY` ek dosyası ortamları daraltıyor ve sınıflandırıcı ekliyor. Biçim: sürüm 1 (yalnızca
     ortamlar) ya da 2 (en çok 64 uç nokta ile sınıflandırma). Herhangi bir şüphe yazmayı reddediyor.
     `--check-database-write-policy [--validate-stdin]` Go ile aynı durum satırını ve çıkış kodunu veriyor; 26
     politika metni, ek dosya ve bağlantı/dizin/büyük dosya durumları Go ile karşılaştırılıyor.
   - **Hazırlanan düzenlemeler** (`changes.rs`). `plan` salt okunur bir işlemde her güncelleme, ekleme ve silme için
     parametreli ifadeyi ve satır korumasını (`SELECT … FOR UPDATE`) üretiyor; özet (digest) Go'nun JSON'u
     (`Version`, `WriteEnvironment`, kimliksiz bağlantı, nesne, tablo OID'i, sütunlar, ifadeler) üzerinden SHA-256.
     `apply` tabloyu `ROW EXCLUSIVE` kipte kilitliyor, planı yeniden kurup özeti karşılaştırıyor, politikayı
     okuyor, her satırı korumayla doğrulayıp yazıyor (tam bir satır değişmeli), politikayı yeniden okuyup
     onaylıyor. Onay sırasındaki hata ya da kesinti `change_outcome_unknown` ve "The database did not confirm
     commit: …". Go gibi doğrudan yazılabilir bağlantıda SIGTERM dinlenmiyor (süreç ölüyor, sunucu geri alıyor),
     zaman aşımında istek iptal edilmiyor, bağlantı kapatılıyor; SSH üzerinden SIGTERM dinleniyor. Yalnızca
     `write_environment` taşıyan istekler (uygulama hep gönderiyor) burada; ortamsız eski istekler Go'ya gidiyor. Canlı
     test her durumu iki sürücüde aynı şablondan kopyalanan veritabanında çalıştırıp yanıtı ve `pg_dump` çıktısını
     karşılaştırıyor: 32 plan, 16 uygulama (ertelenmiş benzersizlik ihlaliyle onay hatası dahil), politika
     retleri, ek politikalar, ASCII dışı ve denetim karakterli ad ve değerler (özet baytları), kilit zaman aşımı,
     doğrudan bağlantıda SIGTERM, SSH üzerinden uygulama ve SSH üzerinden güncelleme ya da onay sırasında SIGTERM
     (ikincisi `change_outcome_unknown`). Uç nokta sınıflandıran politika altında (`protectClassifiedRowEdits`)
     uygulama tabloyu içe aktarma gibi kilitliyor; desteklenmeyen tür ya da güvensiz operatör, başka tabloya basamaklanan
     silme, üretilmiş sütun ve basamaklı yabancı anahtarın başvurduğu sütunun güncellenmesi reddediliyor. MySQL'de
     silme Oracle MySQL'de InnoDB sözlüğünden gelen yabancı anahtar olmadığıyla, yazmadan önce ve sonra kanıtlanıyor
     (MariaDB'de reddediliyor); güncellemede dizinli ve `ON UPDATE` sütunları korunuyor. Onaydan önce politika yeniden
     okunuyor; işlem sırasında sınıflandırmaya başlayan politika reddediyor. Canlı testler bunları (MySQL incelenen SQL
     yazmaları dahil) iki sürücüde karşılaştırıyor.
   - **İncelenen SQL yazma** (`sql_write.rs`, `import_values.rs`). Tek bir `INSERT`, `UPDATE` ya da `DELETE` küçük
     bir dilde ayrıştırılıyor (Go'nun belirteç sınırları, ayrılmış sözcükleri ve sayı dilbilgisiyle), `{{ad}}`
     parametreleri bağlanıyor, değerler hedef sütunun türüne göre denetlenip metin olarak gönderiliyor: tamsayı
     aralığı, `float` tam gösterimi, `numeric` duyarlığı ve ölçeği, `varchar` uzunluğu, JSON geçerliliği (Go'nun 10.000
     derinlik sınırı ve vekil çiftleri), tarih ve zaman damgası için Go'nun `time.Parse` davranışı (birden çok boşluk,
     virgüllü kesir, `+24:00`), UUID ve `\x` bytea. İnceleme tekrarlanabilir okumalı salt okunur bir işlemde tabloyu
     kilitliyor, kimliğini, sütunlarını, veri envanterini ve düzen sürümünü okuyor, yan etki korumalarını (özel
     operatörler, üretilen sütunlar, basamaklı yabancı anahtarlar) uyguluyor, eşleşen satırların sürümlerini (en çok
     50) özetliyor. Uygulama aynı adımları `SHARE ROW EXCLUSIVE` kilidiyle yapıp özeti karşılaştırıyor, politikayı iki
     kez okuyor ve tam satır sayısını bekliyor; onay hatası `commit_unconfirmed` (sonuç bilinmiyor), serileştirme ve
     kilitlenme `conflict`. Politika denetimi (yalnızca uygulamada) istek denetimlerinden önce, Go'daki sırayla.
     Canlı test 14 uygulanan, 41 reddedilen ifadeyi, parametre türlerini ve retlerini, istek ve politika durumlarını,
     tutulan tabloda kilit zaman aşımını ve SIGTERM'i (salt okunur incelemede `cancelled`, yazılabilir uygulamada
     süreç sonu) iki sürücüde karşılaştırıyor.
   - **Şema göçü** (`migration.rs`). Kaynak ad alanının tablolarının sonuna eklenmiş sütunları hedefe ekliyor; iki
     anlık görüntünün ekleme kanıtları (yapı ve sütun bildirim özetleri, tanıklar) başka hiçbir farkın olmadığını
     göstermeli. Kaynak salt okunur ikinci bağlantıdan, hedef aynı işlemde okunuyor; adımlar tablo adının bayt
     sırasıyla, kanıtların çıkardığı eklemelerle birebir eşleşmeli. Özet iki bağlantının parolasız yolunu, tablo
     kimliklerini (veritabanı, ad alanı, ilişki OID'leri) ve deyimleri bağlıyor; uygulama `ACCESS EXCLUSIVE` kilidi
     (2 sn kilit zaman aşımı), olay tetikleyici denetimi, son görüntü karşılaştırması ve iki politika okumasıyla
     işliyor. Go her göç için SIGTERM dinlediğinden Rust da dinliyor (salt okunur incelemede iptal isteği, yazılabilir
     uygulamada bağlantıyı kesme). Canlı test başarılı göçleri, 13 kanıtlanmayan ya da uyuşmayan planı, 24 istek
     denetimini, politikayı, olay tetikleyiciyi, kilit zaman aşımını, SIGTERM'i ve SSH atlama sunucusu üzerinden
     (her iki bağlantı, yalnız hedef, yalnız kaynak) incelemeyi ve uygulamayı karşılaştırıyor. Özet veritabanı
     OID'sini bağladığından uygulamalar çapraz doğrulanıyor: Go'nun özetiyle Rust, Rust'ın özetiyle Go uyguluyor.
   - **İçe aktarma** (`import.rs`). CSV için Go'nun `encoding/csv` okuyucusu (boş satırları atlama, `\r\n`
     normalleştirme, sondaki `\r`, sıkı tırnak kuralları) ve `\N`/`\E`/`\Q`/`\\` hücre kodlaması
     (`strconv.Unquote` birebir), JSON Lines için satır başına tek nesne, tekrarsız anahtar, skaler değer ya da
     `{"$binary": …}`, sayılar yazıldığı gibi. Hücreler `import_values.rs` kurallarıyla sütuna bağlanıyor (CSV sayı ve
     mantıksal dönüşümü, eski UTC tarih ve zaman damgası biçimleri dahil). İnceleme özeti belge ile tablo kimliğini,
     sütunları ve eşlemeyi bağlıyor; uygulama `SHARE ROW EXCLUSIVE` kilidiyle satır satır ekliyor, sınıflandırılmış
     politikada hedefi koruyor ve politikayı üç kez okuyor. SQLite tablosu kopyası (`sqlite-jsonl`) satırların
     `record_send` özetleriyle tablodakini karşılaştırıyor (zaten eşleşen, çakışan, sonradan doldurulan). Uygulama
     isteği 22 MB'a kadar burada yanıtlanıyor. Canlı test geçerli CSV ve JSON Lines belgelerini, 36 reddedilen belge
     ya da hücreyi, eşleme ve istek denetimlerini, politikayı (sınıflandırılmış dahil), SQLite kopyasını, kilit
     zaman aşımını ve SIGTERM'i iki sürücüde karşılaştırıyor.
   - **Veri aktarımı** (`transfer.rs`). Kaynak tablo kendi salt okunur anlık görüntüsünde düzen ve satır
     sürümleriyle doğrulanıyor; hedefte tablo kilitleniyor, düzen ve sütunlar eşleştiriliyor, her seçili satır için
     ekleme, güncelleme ya da silme çıkarılıyor. İnceleme deyimleri döndürüyor; uygulama yabancı anahtarla korunan
     sütunları, basamaklı silmeleri ve sınıflandırılmış politikayı denetliyor, satırları yazıyor, son görüntüyü
     yeniden okuyor ve kaynağı commit öncesi bir kez daha doğruluyor. Anahtar biçimleri: özet (`key`), işaretli tamsayı
     (`signed_key`) ve UUID içeren tipli anahtar (`typed_key`). İki oturum Go'daki gibi aynı 90 saniyelik bağlamı
     paylaşıyor (`with_session_until`); SIGTERM incelemeyi ya da SSH atlamalı aktarımı iptal ediyor, aksi halde süreci
     bitiriyor. Canlı test her sürücü için düzenleri yeniden okuyarak karışık, dizinli, UUID, uyumsuz, korunan,
     basamaklı silme, politika, istek, kilit, SIGTERM ve SSH atlamalı durumları karşılaştırıyor.
5. MySQL ve MariaDB için aynı sıra.
6. SQL Server: **bitti.** `tiberius` yerine kendi TDS 7.4 istemcimiz (`tds.rs`): PRELOGIN içinde TLS, LOGIN7,
   token akışı, `sp_executesql` RPC'si (parametre bildirimleri go-mssqldb'ninkiyle aynı: `nvarchar(n|max)`,
   `bigint`, `float`, `real`, `bit`, `varbinary`, NULL için `nvarchar(1)`), işlem yöneticisi istekleriyle
   serializable begin/commit ve değerlerin go-mssqldb anlamıyla çözümü (kod sayfaları `tds_codepages.bin`).
   Dilimler: bağlantılar ve tanılama, kataloglar, `open-object`, `query`/`explain` (Go'nun SELECT dilbilgisinin
   tamamı, `sqlserver_select.rs`), yapı ve ilişkiler, dışa aktarma (korumalı ifade ve gözcü sütunu,
   `sqlserver_export.rs`) ve satır düzenleme (`sqlserver_edit.rs`). Canlı test (`tests/live_sqlserver.rs`, Docker'da
   SQL Server 2022) her dilimi Go ile karşılaştırıyor. Satır düzenlemede yazma yalnız sınıflandıran makine
   politikasının tam kuralıyla mümkün; bu makinede kök dizinde politika olmadığı için Go ile karşılaştırma reddetme
   yollarında (`invalid_request`, `policy_denied`) yapılıyor. Yazma yolu, yalnız debug derlemede açılabilen
   `test-machine-policy` özelliğiyle (`DATAFLECT_TEST_MACHINE_POLICY`) uçtan uca deneniyor; özellik release
   derlemesinde `compile_error!` veriyor. Özetler Go'nun birim testlerinden ve geçici bir Go testinden alınan
   vektörlerle birim testlerinde sabit.
7. SSH atlama sunucusu (`ssh_bastion.go`). OpenSSH alt süreci kullanıyor, bu yüzden Rust'a geçişi doğrudan.
8. Go derlemesinin, `driver/` klasörünün ve `build-driver.sh`'ın silinmesi. **Bitti.**

## Kalan iş matrisi

**Envanter nasıl çıkarıldı.** Uygulama sürücüyü tek bir yerden başlatıyor (`spawn_driver`,
`workbench_database_postgres_driver.rs`). İşlem adı her zaman `&'static str`. Go'nun dağıtım listesindeki her ad,
uygulamanın test dışı kodunda tek tek arandı. Ayrıca `--capabilities`, `--check-database-driver` ve
`--check-database-recovery-tools` argümanları var. SQLite uygulamada sürücüyü hiç kullanmıyor.

**Uygulamanın gönderdiği işlemler (40).** Motorlar: P = PostgreSQL, M = MySQL/MariaDB, S = SQL Server.

| İşlem | Motor | Rust |
|---|---|---|
| `verify-profile` | P M S | P (salt okunur), M (salt okunur, doğrudan TLS), S |
| `connection-diagnostics` | S | S |
| `objects`, `lookup-object`, `search-objects` | P M S | P, M, S (salt okunur) |
| `sql-catalog` | P M S | P, M, S (salt okunur) |
| `open-object` | P M S | P, M, S (salt okunur) |
| `query`, `explain` | P M S | P, M, S (salt okunur) |
| `native-schema-names`, `native-schema-snapshot` | P M S | P, M (salt okunur); S yalnızca adlar (Go S anlık görüntüsünü reddediyor) |
| `native-data-snapshot` | P M | P, M (salt okunur) |
| `relation-structure`, `object-relationships` | P M S | P, M, S (salt okunur) |
| `diagnose-query` | P M | P, M (salt okunur; Go MySQL için bağlanmadan `unsupported` der). Uygulama S için göndermiyor. |
| `native-query-script` | P M | P, M (salt okunur). Uygulama S için göndermiyor. |
| `native-data-scan`, `native-data-probe` | P M | P, M (salt okunur) |
| `native-data-transfer` | P M | P, M |
| `check-row-edits` | M | M (salt okunur, `native_review`) |
| `plan`, `apply` | P M | P (yazılabilir, ortamlı), M (yazılabilir, `native_review`) |
| `native-sql-write-review`, `native-sql-write-apply` | P M | P, M |
| `native-migration-review`, `native-migration-apply` | P M | P, M (doğrudan bağlantılar) |
| `native-import-inspect`, `native-import-preview`, `native-import-apply` | P M | P, M |
| `native-export-csv`, `native-export-jsonl` | P M S | P, M, S (salt okunur) |
| `native-postgres-backup`, `native-postgres-restore-review`, `native-postgres-restore-apply` | P | P (Unix) |
| `native-mysql-backup`, `native-mysql-restore-review`, `native-mysql-restore-apply` | M | M (Unix) |
| `session-activity` (M), `native-postgres-session-activity` (P) | P M | P, M (salt okunur) |
| `native-sqlserver-row-review`, `native-sqlserver-row-apply` | S | S (her istek; Go'ya hiç devredilmiyor) |
| `--check-database-recovery-tools` | — | rapor ve tüm `--identity=` (Unix) |
| `--check-database-write-policy` | — | bitti |

"P (salt okunur)": doğrudan TLS, istemci sertifikası ve SSH atlama sunucusu dahil. Motor sütunu Go'dan ve
uygulamadaki istek denetimlerinden okundu. Her dilimde ilgili Go kodu yeniden okunarak
doğrulanacak.

**Bağlantı biçimleri.** Uygulama okuma işlemlerini her zaman salt okunur bağlantıyla gönderiyor; yazılabilir bağlantı
yalnızca yazma işlemlerinde var. `local_plaintext` ve `path` uygulamadan hiç gelmiyor. Okuma işlemleri için kalan
biçimler:
- **İstemci sertifikası (mTLS): bitti** (`identity.rs`). Go'nun `tlsClientCertificate` kuralları (PEM biçimi, boyut,
  kullanım alanları, geçerlilik, zincir sırası ve imzaları, anahtar eşleşmesi), sunucunun kabul ettiği yayıncı ve
  imza algoritması denetimi, oturum sürdürmenin kapatılması ve sertifikası sunulmamış bağlantının reddi. Go'nun
  `TestTLSClientCertificateValidation` testi çevrildi; canlı testte istemci sertifikası isteyen bir kümede geçerli
  sertifika, 11 hata durumu ve sertifika istemeyen sunucu Go ile bayt bayt aynı.
- **SSH atlama sunucusu: bitti** (`ssh.rs`). `/usr/bin/ssh -W` alt süreci Go'nun sabit seçenekleriyle (katı ana makine
  anahtarı, `BatchMode`, yönlendirme ve kabuk yok); `DATAFLECT_SSH_CONFIG`; temizlenmiş ortam (`LC_ALL=C`, yalnızca
  mutlak `SSH_AUTH_SOCK`). Veritabanından hiç bayt gelmeden biten yönlendirme `ssh_issue: connection_failed`; yanıt
  `{"ssh_issue":…,"error":metin}`. İptal ikinci bir yönlendirmeyle sunucuya ulaşıyor. Canlı testte geçici bir `sshd`
  ile doğrulama, sorgu, şema, nesne listesi ve veri anlık görüntüsü; bilinmeyen ve değişmiş ana makine anahtarı, geçersiz
  takma ad, eksik ya da göreli yapılandırma, yanlış parola, yanlış ana makine adı, kapalı port ve yanlış CA Go ile bayt
  bayt aynı. SIGTERM her iki sürücüde sunucudaki sorguyu durduruyor ve geride `ssh` süreci kalmıyor.
  **Bulunan hata:** tokio-postgres iptal isteğini yazıp hemen dönüyordu; yönlendirme kapanınca istek yükte sunucuya
  ulaşmadan kayboluyordu. pgx ve libpq sunucu bağlantıyı kapatana kadar bekliyor; vendored `cancel_query_raw` de
  artık bekliyor (`PATCH.md`).
- **PostgreSQL yedek ve geri yükleme: bitti (Unix)** (`recovery.rs`). `pg_dump`/`pg_restore` Go'nun arama
  sırasıyla bulunuyor; araçlar temizlenmiş ortamda, geçici dizindeki özel (0600) parola, CA ve istemci sertifikası
  dosyalarıyla, `verify-full` TLS ile çalışıyor; standart hata çıktısı atılıyor. Yedek arşivi `pg_restore` ile betiğe
  açılarak doğrulanıyor, sonra `CYDBBKP1` çerçeveleriyle gönderiliyor; çıkış kodları Go'nunkiler (21, 22, 25, 26, 27,
  1). Geri yükleme incelemesi arşivi, sunucu adresini, veritabanı ve rol OID'lerini ve TLS güvenini özetle bağlıyor;
  uygulama veritabanını `template0`'dan bağlantıya kapalı oluşturuyor, PUBLIC yetkilerini kaldırıyor, arşivi tek
  işlemde yüklüyor ve ayrı bir salt okunur oturumla doğruluyor. Sonuç (`before_creation`, `created_unrestored`,
  `unknown`, `restored`) Go'daki adımlarda değişiyor. SIGTERM bayraktan önce yakalanıyor; durdurulan araç öldürülüp
  beklendikten sonra geçici dizin siliniyor. Canlı testte yedek (`:` ve `\` içeren parola, 18 hata durumu, 512 KiB
  sınırı), inceleme özetinin iki sürücüde aynı çıkması, uygulama sonrası veritabanı dökümünün eşitliği, dolu hedef,
  değişmiş inceleme, yetkisiz rol, politika reddi, bozuk arşivler, sunucunun reddettiği uzantı (`created` sonrası
  `unknown`), istemci sertifikasıyla yedek, inceleme ve uygulama Go ile aynı. SIGTERM: işe başlamadan (yedekte çıkış 1,
  geri yüklemede `cancelled`) ve `template0` başka oturumca tutulurken `CREATE DATABASE` beklerken (`failed`/`unknown`)
  denendi; sunucunun 55006 reddi `failed`/`before_creation`. Her çalıştırmadan sonra özel `TMPDIR` boş kalıyor (parola
  ve anahtar dosyaları siliniyor). `pg_restore` sürerken gelen SIGTERM (yalnızca geri yüklenen veritabanında uyuyan
  bir materialized view ile) iki sürücüde `cancelled`/`unknown`, oluşturulan veritabanı kalıyor. `created_unrestored`
  yolu canlı testte tetiklenemedi; Go ile kod okunarak eşlendi. `--check-database-recovery-tools` (toplu rapor ve
  postgres/mysql/mariadb kimlikleri) de Rust'ta. **Windows'ta** iptal olayı ve geçici dizin kurallarıyla
  birlikte Rust'a taşındı (derlendi, çalıştırılmadı; bkz. Açık riskler).
- **MySQL/MariaDB protokol istemcisi ve `verify-profile`: bitti** (`mysql.rs`). go-sql-driver'ın el sıkışması
  (yetenek bayrakları, MariaDB genişletilmiş bayrakları, utf8mb4_general_ci, Go'nun bağlantı öznitelikleri ve
  `program_name`), SSL isteği ve `tls.rs` ile TLS, kimlik doğrulama (`caching_sha2_password` hızlı ve tam yol,
  `mysql_native_password`, TLS içinde `sha256_password`, MariaDB `client_ed25519`; eklenti değişimi ve varsayılana
  dönüş), paket bölme ve sıra denetimi, `COM_PING`, `COM_QUERY` metin sonuçları, çoklu sonuç atma ve `COM_QUIT`.
  İstemci sertifikasının sunulduğu, Go'daki gibi giriş bittikten sonra denetleniyor. İptal Go'daki gibi soketi kapatmak
  (`KILL` yok); doğrudan MySQL okumasında Go SIGTERM'i yakalamıyor, Rust da yakalamıyor. Canlı testte (`live_mysql.rs`)
  geçici MySQL 8.4 ve MariaDB 11.8 sunucularında 16 durum (yanlış ve boş parola, UTF-8 ve `:`/`\` içeren parola,
  bilinmeyen ve yetkisiz kullanıcı, olmayan ve yetkisiz veritabanı, yanlış ad, kapalı port, yanlış ve geçersiz CA,
  sistem kökleri, `REQUIRE X509` ile sertifikasız ve sertifikalı giriş), `sha256_password` ve `client_ed25519`
  kullanıcıları ve TLS'siz sunucular Go ile aynı. Oturum saat dilimi ve SSH atlama sunucusu hâlâ Go'da.
- **MySQL `query` ve `explain`: bitti.** İkili protokol (`COM_STMT_PREPARE`/`EXECUTE`/
  `CLOSE`, `binaryRows.readRow` ve go-sql-driver'ın tarih ve saat biçimleri), `sql_mode`'a göre MySQL lehçesiyle
  okuma denetimi (`sql_check::Dialect`), `mysqlServerFlavor` ve önizleme süre sınırı, `typeDatabaseName`'e göre
  ikili sütunların onaltılık önizlemesi. Canlı testte iki sunucuda tüm sayı, kayan nokta, ondalık, bit, tarih ve
  saat (sıfır tarih, eksi ve 100+ saat, kesirli saniye), metin, ikili, JSON, ENUM/SET ve geometri tipleri, satır ve
  sütun sınırı, `SHOW`, `TABLE`, `VALUES`, reddedilen ifadeler, sunucu hataları, `NO_BACKSLASH_ESCAPES` ve
  `ANSI_QUOTES` oturumları ve süre aşımı Go ile aynı. İmleçteki ifade (`spans::scan_in`: `#` ve `-- ` yorumları,
  ters tırnak, `--\x7f`, çalıştırılabilir yorum, `DELIMITER` ve yordamsal ifadelerin reddi) ve `{{ad}}`
  parametreleri (`?` işaretleri; değerler go-sql-driver gibi LONGLONG, DOUBLE, TINY, STRING ya da NULL olarak
  `COM_STMT_EXECUTE` içinde) de Go ile aynı. İmleçteki `explain` PostgreSQL'deki gibi Go'da.
- **MySQL `objects`, `lookup-object`, `search-objects`: bitti.** Argümansız katalog sorgusu metin protokolüyle,
  argümanlı olanlar database/sql gibi hazırlanıp ikili protokolle; `@@lower_case_table_names`'e göre geçerli
  veritabanı, ikili ad karşılaştırması ve sıralaması, 1000 nesne ve 100'lük arama sayfası sınırı canlı testte Go
  ile aynı.
- **MySQL `open-object`: bitti.** Salt okunur işlemde görünürlük denetimi, `listColumns` (birincil anahtar sırası,
  INVISIBLE sütunlar aramadan çıkar), `locate(lower(?),lower(CAST(... AS CHAR)))` süzgeç ve aramaları, sıralama ve
  50'lik sayfalar. Argümansız sayfa metin protokolüyle gelir; go-sql-driver'ın `textRows` dönüşümü (tamsayılar,
  `float32`/`float64`, işaretsiz BIGINT) `text_values` ile aynı. Sütun yetkisiyle görünen tablo Go'daki gibi hata.
- **MySQL `native-query-script`: bitti.** Tekrarlanabilir okumalı salt okunur işlem, önizleme bütçesi, `sql_mode`'a
  göre ifade sınırları (istekteki aralıklarla aynı olmalı), her ifade önce hazırlanıp sonra ikili protokolle
  çalışır; ifadeler arasında `sql_mode` değişirse betik geçersiz. Go bu işlemde SIGTERM'i yakaladığı için Rust da
  aynı: iptal ya da süre aşımında bağlantı `COM_QUIT` göndermeden kesilir ve yanıt ifadenin sırasını taşır.
- **MySQL `relation-structure`: bitti.** Sütunlar (birincil anahtar sırası, kimlik ve üretilmiş sütunlar), seçme
  yetkisi olmayan kullanıcıda `SHOW CREATE TABLE` ile sütun doğrulaması, kısıtlar (`KEY_COLUMN_USAGE`'dan yeniden
  yazılan anahtar tanımları; MariaDB'de katalogda gizlenebilen kısıtlar `SHOW CREATE TABLE`'dan eklenir), dizin
  parçaları ve görünüm tanımı Go ile aynı. Hata metinleri go-sql-driver'ınki (`Error N (DURUM): ileti`);
  `mysql_catalog.rs` bu işlemin ve ilişkiler ile şema anlık görüntüsünün ortak okumalarını taşıyor.
- **MySQL `native-schema-names` ve `object-relationships`: bitti.** Ad listesi `@@lower_case_table_names`'e göre
  geçerli veritabanı (sistem veritabanlarında boş). İlişkilerde katalogun kısıtı göstermediği eşlemeler (MariaDB)
  `relationships_limited` ile atlanır; tablo yetkisi olmayan kaynak tabloların yabancı anahtar sütun sayısı
  `SHOW CREATE TABLE` ile doğrulanır.
- **MySQL `native-schema-snapshot`: bitti.** Katalog toplama (`collect`) artık PostgreSQL ve MySQL için ortak bir
  okuyucu üzerinden çalışıyor. MySQL'de yetkiler (`SCHEMA_PRIVILEGES`/`TABLE_PRIVILEGES`), tablo başına
  `SHOW CREATE TABLE` doğrulaması (parmak izi `AUTO_INCREMENT=` olmadan), `SHOW INDEX` ile birincil anahtar sırası,
  sütun ekleme kanıtı (`mysqlAppendProof`) ve dizin kanıtı (`definitions` dahil) ile `STATISTICS` karşılaştırması
  Go ile aynı; `ANSI_QUOTES` ve `NO_BACKSLASH_ESCAPES` oturumları da denendi.
- **MySQL `native-data-snapshot`: bitti.** InnoDB tablosu, görünürlük ve sütun doğrulaması, `SHOW INDEX` birincil
  anahtarı, UTC oturumunda ikili protokolle okunan değerlerin parmak izleri (işaretsiz BIGINT, FLOAT'ın 32 bit
  gösterimi, BIT ve ikili sütunlar), `CREATE_TIME` ve `AUTO_INCREMENT=` olmadan tanım ile düzen özeti; silme desteği
  yalnızca MySQL'de ve InnoDB sözlüğünde gelen yabancı anahtar yoksa. Go ile aynı.
- **MySQL `native-data-scan` ve `native-data-probe`: bitti.** Taramada birincil anahtar tek yönlü bir BTREE olmalı
  (`SHOW INDEX`, `Collation` A ya da D); anahtar `tinyint`–`bigint` tamsayılar, `bigint unsigned` işaretsiz parça.
  Sorgular `FORCE INDEX (PRIMARY)` ile; bileşik anahtarda satır karşılaştırması yerine önek eşitlikleri ve son
  parçada eşitsizlik. İşaretsiz parametre ikili protokolde işaretsiz bayrağıyla gidiyor. Düzen özeti artık `limit`
  ile okunamayan şekli ayırıyor; yoklama ve aktarım bunu Go gibi koruyor (PostgreSQL için de). Go ile aynı.
- **MySQL `native-export-csv` ve `native-export-jsonl`: bitti** (`mysql_export.rs`). Sorgu her zaman hazırlanmış
  ikili protokolle, süzgeçsiz ilişki metin protokolüyle, süzgeçli ilişki yine ikili protokolle okunuyor; değerler
  go-sql-driver'ın verdiği gibi (tamsayı ve kayan sayılar sayı, gerisi bayt), tür adları `typeDatabaseName` ile.
  TIMESTAMP oturumun sabit saat diliminden UTC'ye taşınıyor; sabit dilim yoksa çıkış kodu 24. Go ile aynı.
- **MySQL oturum saat dilimi (`mysql_session_time_zone`): bitti.** Go'nun profil kuralına uyan dilim (-13:59 ile
  +14:00 arası sabit ofset, `-00:00` ve `-14:00` hariç) girişten hemen sonra `SET time_zone = '…'` ile uygulanıyor
  (`handleParams`) ve düzen ile şekil özetlerindeki bağlantıya giriyor. Geçersiz ya da MySQL dışı dilim Go'ya kalıyor
  (Go isteği reddediyor). MariaDB'nin kabul etmediği uçlarda (-13:59, +14:00) giriş her iki sürücüde aynı biçimde
  başarısız. Doğrulama, sorgu, tablo açma, veri anlık görüntüsü, tarama ve dışa aktarma Go ile aynı.
- **MySQL SSH atlama sunucusu: bitti.** Salt okunur MySQL ve MariaDB işlemleri `ssh_bastion` ile de Rust'ta.
  Bağlantı, PostgreSQL'deki `ssh -W` iletimini kullanıyor. Veritabanı tek bayt göndermeden biten iletim, Go'nun
  `sshDatabaseConnector`'ı gibi `connection_failed` SSH sorunu. Atlama sunucusu varken SIGTERM her işlemde dinleniyor,
  böylece OpenSSH süreci sürücüden uzun yaşamıyor. Canlı testler her işlemi `jump` üzerinden, bilinmeyen ve değişmiş
  ana makine anahtarıyla, geçersiz adla, eksik yapılandırmayla, yanlış parola, CA ve kapalı uçla Go ile karşılaştırıyor.
- **MySQL hücre düzenlemeleri (`check-row-edits`, `plan`, `apply`): bitti.** `native_review` (development ya da
  staging) ile gelen düzenlemeler Rust'ta. Tablo görünür bir InnoDB tablosu olmalı ve tetikleyicisi olmamalı; bunu
  kanıtlamak için doğrudan TRIGGER yetkisi gerekiyor. Kimlik, AUTO_INCREMENT sayacı çıkarılmış tanımın özeti. Anahtar
  sırası `SHOW INDEX`'ten geliyor. FLOAT anahtar, ızgaranın gösterdiği float32 değeri float64 olarak bağlıyor. Plan
  argümanları Go'nun `[]any` JSON'uyla aynı biçimde yazılıyor (sayılar, işaretsiz sayılar, Go float biçimi); `raw_value`
  özelliği bu yüzden açık. Uygulama tabloyu `FOR UPDATE` ile kilitliyor, katı kipe geçiyor, her satırdan önce korumayı
  doğruluyor ve her yazımdan sonra uyarı sayıyor. Sınıflandıran politika Go'da kalıyor. Canlı testler planları, hata
  metinlerini ve uygulamaları (aynı başlangıç satırlarından, sonraki satırlar dahil) iki sürücüde karşılaştırıyor.
- **MySQL incelenen SQL yazma (`native-sql-write-*`): bitti.** Ayrıştırıcı ve derleyici motoru biliyor: MySQL'de ad
  tırnağı ters tırnak, çıplak adlar küçültülmüyor, `X'..'` bayt değeri, tek tırnaklı metinde ters bölü desteklenmiyor
  (iki kaçış kipi farklı okur), yer tutucu `?`, `ONLY` yok. `hex.DecodeString` gibi yalnız ASCII onaltılık rakamlar
  kabul ediliyor (önceki `from_str_radix` "+f"yi geçiriyordu). Değerler `import_values`'in MySQL kolundan geçiyor:
  BLOB/TEXT bayt sınırları, BINARY(n) tam genişlik, TINYINT/BOOLEAN için Boolean, UNSIGNED aralığı; bağlama için
  `Typed::Bytes` eklendi. Hedef kilidi (`mysqlNativeImportTarget`) kimliğe oturum `sql_mode`, saat dilimleri ve
  karakter kümesini katıyor; güncelleme üretilmiş, `ON UPDATE` ya da dizinli sütuna dokunamıyor. Uygulama
  `NO_AUTO_VALUE_ON_ZERO` ile katı kipte çalışıyor, etkilenen satır sayısını ve uyarıları denetliyor. Sınıflandıran
  politika (silme topolojisi) Go'da kalıyor. Canlı testler incelemeleri ve uygulamaları (sonraki satırlar dahil) iki
  sürümde karşılaştırıyor.
- **MySQL içe aktarma (`native-import-*`): bitti.** CSV ve JSON Lines MySQL tablosuna (SQLite kopyası yalnız
  PostgreSQL'de; MySQL için Go gibi `invalid_request`). Hedef kilidi SQL yazmayla ortak; oturumun sabit ofseti varsa
  ofsetli bir `TIMESTAMP` o ofsetin duvar saatine çevriliyor (`mysqlImportTimestamp`), yoksa hücre `invalid_value`.
  Uygulama katı kipte satır satır ekliyor; her satırdan sonra uyarı varsa `invalid_value`, izin hatası
  `target_unavailable`, başka sunucu hatası o satırda `conflict`. Sınıflandıran politika MySQL'de ek koruma istemiyor,
  yalnız izin denetimi iki kez yapılıyor. Canlı testler önizlemeleri, uygulamaları ve sonraki satırları iki sürümde
  karşılaştırıyor. Testlerdeki `compare_in` artık sorgu süresini (`query_elapsed_ms`) karşılaştırmıyor; yük altında
  0 ile 1 ms farkı testi rastgele bozuyordu.
- **MySQL veri aktarımı (`native-data-transfer`): bitti.** Kaynak ve hedef ayrı bağlantılarda, ikisi de
  REPEATABLE READ (InnoDB kayıt ve aralık kilitleri). Değerler ikili protokolden geldiği gibi saklanıyor ve database/sql
  gibi geri bağlanıyor: FLOAT double'a genişliyor, BIT ve `bigint unsigned` işaretsiz sayı oluyor, gerisi bayt. Hedef
  kilidi SQL yazmayla ortak; güncelleme dizinli ya da `ON UPDATE` sütuna dokunamıyor. Silme, Oracle MySQL'de yazma
  kilidi altında ve iki kez InnoDB sözlüğüyle (PROCESS gerekiyor) denetleniyor; MariaDB'de `delete_verification`.
  MySQL'de aynı hedef karşılaştırması veritabanını değil tabloyu ayırt ediyor (Go gibi). SIGTERM yalnız iki uçtan
  birinde SSH varken dinleniyor. Canlı testler incelemeleri, uygulamaları ve sonraki satırları iki sürümde
  karşılaştırıyor. Not: MariaDB'de bir güncelleme ile ekleme birlikte uygulandığında Go da `conflict` veriyor
  (sonraki görüntü farklı); Rust aynı sonucu veriyor.
- **MySQL şema göçü bitti** (`mysql_migration.rs`): bir tablonun sonuna yalnız boş olabilen `INT` sütunlar, tek
  `ALTER TABLE … ALGORITHM=INSTANT` ile. Kaynak salt okunur bir işlemde tablonun meta verisini tutuyor; inceleme hedefi
  kendi salt okunur işleminde, uygulama `LOCK TABLES … WRITE` altında okuyor. Tek tablo katalog sorguları
  (`catalog_queries(present, true)`), yetkiler (SELECT, TRIGGER; hedefte ALTER ve şemada LOCK TABLES),
  `verify_table` ve ekleme kanıtı şema anlık görüntüsüyle ortak. Özet sunucu kimliğini (`server_uuid` /
  `server_uid`) ve InnoDB sözlüğündeki tablo kimliğini bağlıyor (PROCESS gerekiyor). SSH ya da yerel düz bağlantı
  isteği geçersiz. Canlı testler incelemeyi, uygulamayı ve sonraki sütunları iki sürümde Go ile karşılaştırıyor.
- **MySQL yedekleme ve geri yükleme bitti** (`recovery/mysql.rs`). Yedek, aynı oturumda DDL çitini
  (`LOCK INSTANCE FOR BACKUP` / `BACKUP STAGE BLOCK_DDL`) tutarken envanteri, `mysqldump`/`mariadb-dump` anlık
  görüntüsünü ve son envanteri alıyor; dökümün geri yüklemenin kabul ettiği SQL alt kümesinde olduğunu doğruluyor ve
  `CYMYSQL1` manifestli arşivi çerçeveliyor. Geri yükleme hiç istemci çalıştırmıyor: arşivi doğruluyor, tam yetkileri
  (`SHOW GRANTS`) denetliyor, tabloları oluşturuyor, satırları tek işlemde, yabancı anahtarları en son ekliyor ve sonucu
  doğruluyor. Canlı testler ~6 MB arşivle (birden çok INSERT, 64 KiB çerçeveler) yedek baytlarını, ret çıkış
  kodlarını, inceleme/uygulama yanıtlarını (`permissions`, `unsupported` dahil), geri yüklenen sütunları ve satır
  sağlamasını iki sürümde Go ile karşılaştırıyor. SIGTERM, istemci sertifikalı seçenek dosyası,
  `created_unrestored`/`unknown`, 512 MiB sınırı ve dökümün stderr uyarısı canlı testte tetiklenmedi; Go ile kod
  okunarak eşlendi.
- **MySQL sırası.** (1) `query`: Go önizlemeyi önizleme bütçesi için `max_execution_time` (MySQL) ya da
  `max_statement_time` (MariaDB) koyup `PrepareContext` ile çalıştırıyor, yani değerler argümansız sorguda da
  **ikili protokolle** (`COM_STMT_PREPARE`/`EXECUTE`/`CLOSE`, `binaryRows.readRow`) geliyor; `checkReadQuery`'nin
  `sql_mode` (`NO_BACKSLASH_ESCAPES`, `ANSI_QUOTES`) ve `#`/`-- ` yorumlarıyla MySQL kolu, `mysqlServerFlavor`,
  `formatValue`'nun MySQL tipleri. (2) `objects`, `open-object`, `lookup-object`, `search-objects`, `sql-catalog`.
  (3) şema adları ve anlık görüntüleri, `relation-structure`, `object-relationships`, `diagnose-query`,
  `session-activity`. (4) `native-query-script`, veri anlık görüntüsü, tarama ve yoklama, dışa aktarma. (5) yazma
  işlemleri (`check-row-edits`, `plan`/`apply`, SQL yazma, göç, içe aktarma, aktarım). (6) yedek ve geri yükleme
  (`mysqldump`/`mariadb-dump`). Her dilimde hem MySQL 8.4 hem MariaDB 11.8 Go ile karşılaştırılacak.
- **Ayar denetiminin sırası:** Go bağlantı ayarlarını (SSH, ana makine, TLS) bağlantı havuzunu açarken, işlemin kendi
  denetiminden önce yapıyor; Rust'ta `postgres::settings` aynı sırayı izliyor.
- **Bulunan fark: veri anlık görüntüsünün düzen özeti** Go'nun kimlik bilgileri çıkarılmış `source` yapısını tüm
  alanlarıyla (SSH takma adı dahil) içeriyor; Rust artık aynı alanları aynı sırayla kullanıyor.

**Kullanılmayan Go işlemleri (40).** Uygulama bunları hiç göndermiyor: SQLite işlemleri, eski `data`/`export-*`/
`import-*` yolları, `columns`, `indexes`, `triggers`, `constraints`, `definition`, `count-rows`, `schema-snapshot`,
`storage-usage` ve benzerleri. Bunlar taşınmadı; Go ile birlikte kalktı.

**Test ortamları.** PostgreSQL 17/18, MySQL 8.4 ve MariaDB 11.8 Homebrew'da kurulu; yerel test kümeleri bunlarla
kurulacak. SQL Server macOS'ta yerel çalışmıyor; kullanıcı onayıyla Docker'da `mssql/server:2022-latest`
(`linux/amd64`) kullanılıyor: `DATAFLECT_TEST_DOCKER=<docker yolu> cargo test --test live_sqlserver`, satır düzenleme
yazma yolu için ayrıca `--features test-machine-policy`.

**Yazma işlemlerinin doğrulaması.** Çıktı eşitliği yetmiyor. Go ve Rust aynı taze veritabanı üzerinde çalıştırılıp
sonuçtaki veritabanı durumu karşılaştırılacak. İşlem ortasında SIGTERM ve `change_outcome_unknown` (commit sonucu
bilinmiyor) yolu da denenecek.

**Uygulamanın göndermediği istek biçimleri.** Uygulamanın `Source` yapısında `local_plaintext` ve `path` yok;
okuma işlemleri hep `read_only: true`, yazılabilir bağlantı yalnızca yazma işlemlerinde (`plan`/`apply`, içe aktarma,
aktarım, göç, SQL yazma ve geri yükleme uygulaması) gönderiliyor; PostgreSQL düzenlemeleri hep `write_environment`
taşıyor. Go bu biçimleri (yazılabilir bağlantıda okuma, düz bağlantı, eski `columns`/`data`/`count-rows`/`sqlite-*`
işlemleri, hatta bilinmeyen işlem adları) yine de bağlanıp çalıştırıyordu. Bunlar taşınmadı: `covered()` dışındaki
her istek Go'nun o işlem ailesi için verdiği reddi alıyor: SQL Server düzenlemede `native_sqlserver_edit_issue`, betikte
`query_script_issue`, SQL yazmada `native_sql_write_issue` (parametreler çözülemiyorsa `invalid_parameters`), göç,
içe aktarma, aktarım ve veri işlemlerinde kendi `invalid_request` sorunu, gerisinde
`{"error":"Invalid database request."}`; dışa aktarma çıkış kodu 1. Test kayıtlarındaki 45 ret Go'nunkiyle bayt bayt
aynı. Go'nun yine de yanıtladığı 24 biçim (fazla ya da eksik alan, eski sayfalama, yazılabilir ya da düz SQL Server
bağlantısı) uygulamanın istek kurucularında ve denetimlerinde üretilemiyor; artık reddediliyor.

## Go'dan sonra testler

Go, taşıma boyunca testlerin karşılaştırma ölçütüydü. Silinmeden önce yanıtları `crates/driver/tests/golden/` altına
dondu:

- Testler Go'yu hâlâ aynı yerde çağırıyor (`common::reference()`), ama orada artık Rust sürücüsü çalışıyor. Yan
  etkiler (yazılan satırlar, sunucu günlüğü) ve bir sonraki isteğe taşınan değerler (inceleme özetleri, arşivler) bu
  yüzden hep canlı. Bu yanıtın, Go'nun kayıttaki yanıtına normalleştirilmiş olarak eşit olması gerekiyor.
- Kayıt test adına ve çağrı sırasına göre (`tests/golden/<dosya>/<test>.json`). Eksik, farklı ya da okunmamış bir
  kayıt testi düşürüyor.
- Normalleştirme yalnız çalıştırmadan çalıştırmaya değişeni siliyor:
  - özetler ve uzun hex değerler, testteki ilk görünüş sırasına göre numaralanıyor; bir incelemenin özeti
    uygulamasında aynı numarayla dönmek zorunda,
  - geçen süreler, oturum etkinliğindeki sayılar, SQL Server'ın ürettiği kısıt adları ve uç portları,
  - ikili çıktının SHA-256'sı ve uzunluğu; `pg_dump` arşivleri oluşturma zamanını taşıdığı için yalnız uzunluğu.
- Özetlerin baytları normalleştirmede kayboluyor. Bu yüzden her inceleme özeti (`sql_write`, `changes`,
  `mysql_changes`, `import`, `data_scan`, `data` düzen özeti, `migration`, `mysql_migration`, iki geri yükleme özeti)
  sabit girdi ve sabit sonuçla birim testinde. Değerler, canlı testler bu fonksiyonları Go ile bayt bayt
  karşılaştırırken alındı.
- Yazmadan sonra sunucudan okunan durum (tabloların dökümü) `common::observed` ile o çağrının kaydına ekleniyor; Go'nun
  bıraktığı durum kayıtta, Rust'ınki her çalıştırmada onunla karşılaştırılıyor. Uygulamanın göndermediği ve Rust'ın
  reddettiği biçimlerde kayıt Rust'ın yanıtını taşıyor (`rust`), durum karşılaştırılmıyor.
- Süre karşılaştırmaları kayıttaki Go süresine göre: Go yanıt vermeyen sunucuda 5 sn sonra vazgeçiyordu, iptalde sinyal
  geldiği anda duruyordu (ölçüldü). Rust en fazla 1,5 sn farkla aynısını yapmalı.
- Sürücüler ve test sunucuları sabit bir yerel saat diliminde (`Europe/Istanbul`) çalışıyor; kayıttaki zaman
  damgaları makineye bağlı değil.
- Kayıt iki kez, taze kümelerle alındı ve iki dizin aynıydı. Go olmadan, `test-machine-policy` özelliğiyle ve onsuz
  geçiyor; bozulmuş ya da fazla bir kayıt testi düşürüyor.
- Kayıt şu sürümlerle alındı: PostgreSQL 18.7, MySQL 8.4, MariaDB 11.8 (Homebrew), SQL Server 2022 (16.0.4335.5,
  Docker). Başka bir sürüm başka yanıt verirse ya da bir yanıt bilinçli olarak değişirse `DATAFLECT_GOLDEN=update`
  kayıtları Rust sürücüsünün yanıtlarıyla yeniden yazar; değişiklik `git diff` ile gözden geçirilir. Go ile yeniden
  kayıt için Go derlemesi gerekir (`DATAFLECT_GOLDEN=record DATAFLECT_GO_DRIVER=<yol>`); Go'yu içeren son commit
  `5fc7912`.
- Bilinen boşluk: normalleştirme 16 ve daha uzun küçük harfli hex değerlerin hepsini numaralıyor. İnceleme özetleri
  dışında hex taşıyan değerler (ör. `bytea` hücreleri, satır revizyonları) bu yüzden yalnız eşitlik yapılarıyla
  karşılaştırılıyor. Hücre özetlerinin Go'daki kuralları `data.rs` birim testlerinde
  (`go_digests_use_exact_values_beyond_the_display`).

## TimescaleDB (taşımadan sonra)

Dataflect büyük veri için; TimescaleDB desteği istendi. Go sürücüsü TimescaleDB'yi tanımıyor. Taşıma sırasında
Go ile birebir aynılık hedeflendiği için TimescaleDB davranışı, PostgreSQL okuma adımı Rust'a geçtikten sonra yalnızca
Rust'ta eklenecek. Bugünkü durumda görülen sorunlar ve plan:

- **İç şemalar listeyi dolduruyor.** `_timescaledb_internal` (chunk tabloları), `_timescaledb_catalog`,
  `_timescaledb_config`, `_timescaledb_functions` ve `timescaledb_information` sıradan şemalar gibi görünüyor.
  Binlerce chunk, 1000 nesnelik listeyi hemen dolduruyor. Uzantı varsa iç şemalar ayrı tutulmalı, chunk'lar
  hypertable'ın altında gösterilmeli.
  **Yapıldı (ilk adım):** uzantı veritabanında varsa nesne listesi ve arama (`objects`, `search-objects`) şunları
  göstermiyor: uzantının sahip olduğu şemalardaki her şey (`pg_depend`, `deptype='e'`) ve bir hypertable'ın chunk
  şemasında, onun tablo önekiyle başlayıp `_chunk` ya da `_chunk_compressed` ile biten tablolar. Chunk'lar kullanıcının
  kendi şemasında da (`associated_schema_name`) olabiliyor; o şemadaki diğer tablolar görünmeye devam ediyor.
  `_timescaledb_catalog` sütunları sürümden sürüme değişiyor (2.32'de `chunk` tablosunda `schema_name` yerine `relid`
  var, sıkıştırılmış chunk'lar `chunk` tablosunda yok), bu yüzden katalog `to_jsonb` ile ve yalnız uzun süredir aynı
  kalan `hypertable` sütunlarıyla okunuyor; sütun yoksa hiçbir şey gizlenmiyor. Uzantıyı anlamak için bağlantı başına
  bir sorgu daha atılıyor. Ada göre arama (`lookup-object`) ve açma chunk'lar için çalışmaya devam ediyor.
  Şema anlık görüntüsü, tamamlama şema listesi ve migration bu adımda değişmedi.
- **Hypertable görünümü.** Zaman boyutu ve aralığı, chunk sayısı ve boyutları, sıkıştırma durumu ve oranı, retention
  ve sıkıştırma politikaları, arka plan işleri (`timescaledb_information.*`).
  **Yapıldı:** `relation-structure` yanıtına, yalnız hypertable'lar (tür `table`) ve continuous aggregate'ler
  (tür `view`) için isteğe bağlı bir `timescale` bölümü eklendi: boyutlar (zaman boyutu ve chunk aralığı, alan boyutu ve
  bölüm sayısı), chunk sayısı, toplam boyut, sıkıştırma ayarları (`segment_by`, `order_by`), sıkıştırılmış chunk sayısı
  ve önce/sonra baytları, işler (prosedür, aralık, durum, son çalışma, sonraki başlangıç, hata sayısı, ayarlar).
  Continuous aggregate için okuduğu hypertable, `materialized_only` ve yazıldığı haliyle sorgusu (`query`; görünümün
  kendi tanımı yalnız materialization'dan seçiyor) da geliyor. Nesne türleri değişmedi: düzenleme, içe aktarma, veri
  karşılaştırma ve taşıma yolları `kind == "table"` istiyor ve hypertable onlar için sıradan bir tablo.
  Her parça kendi savepoint'inde okunuyor; sunucuda olmayan bir görünüm ya da kullanıcının çağıramadığı bir fonksiyon
  yalnız o parçayı eksik bırakıyor. Uygulamanın bilmediği boyut türleri gönderilmiyor, çünkü uygulama yanıtı katı
  denetliyor ve geçersiz bir bölüm tüm yapı raporunu reddettirir. Uygulama bu bölümü yapı görünümünde sütunların
  altında "TimescaleDB" başlığıyla gösteriyor. Uzantı olmayan veritabanlarında yanıt aynı; Go kayıtları değişmedi.
  - Uygulama okuyamadığı ya da ilişkiyle uyuşmayan bir `timescale` bölümünü atıyor, raporun geri kalanını
    reddetmiyor: bölüm yalnız ek bilgi.
  - Boyut ve sıkıştırma istatistikleri her chunk'ı geziyor (3000 chunk'ta rapor ~0,9 sn). TimescaleDB parçaları
    `SET LOCAL statement_timeout = 2000` altında koşuyor; süreyi aşan parça eksik kalıyor, rapor işlem süresi içinde
    dönüyor. Canlı test bunu gerçekten tetikliyor: başka bir oturum bir chunk'ı `ACCESS EXCLUSIVE` kilidiyle tutarken
    boyut parçası 2 sn sonra kesiliyor, sütunlar ve boyutlar yine geliyor.
  - Başka bir continuous aggregate üzerine kurulan aggregate'in kaynağı iç materialization tablosu değil, o
    aggregate (tür `view`).
  - Yanıta alan eklendi ama protokol sürümü 32'de kaldı. Bu, uygulama ve sürücü her zaman birlikte dağıtıldığı
    sürece doğru; ayrı dağıtılırlarsa sürüm artırılmalı.
- **Continuous aggregate'ler** görünüm gibi değil, kendi türüyle listelenmeli; yenileme politikası ve gerçek zamanlı
  toplama durumu gösterilmeli.
  **Yapıldı:** PostgreSQL `objects` yanıtı, listelenen ilişkilerden hangilerinin hypertable ya da continuous
  aggregate olduğunu ayrı bir `timescale_objects` listesiyle söylüyor (`timescaledb_information` görünümlerinden,
  işlem dışında okunuyor; okunamazsa liste boş). Uygulama her işareti aynı türden listelenmiş bir ilişkiyle
  eşleştiriyor, eşleşmeyen ya da yinelenen işarette yanıtı reddediyor; nesne ağacı ve nesne seçici bu ilişkileri
  "Hypertable" ve "Continuous aggregate" diye gösteriyor. Türler `table` ve `view` olarak kaldı, düzenleme ve
  karşılaştırma yolları değişmedi. Yenileme politikası ve gerçek zamanlı toplama yapı görünümünde gösteriliyor.
- **Tablo açma.** Hypertable açılırken varsayılan sıralama zaman sütununa göre azalan olmalı (en yeni veri önce),
  sayfa sorgusu chunk budamasından yararlanmalı. `OFFSET` ile derin sayfalama büyük tablolarda yavaş; zaman
  aralığına göre (keyset) sayfalama gerekiyor.
  **Yapıldı:** sıralamasız açılan bir hypertable (tür `table`, ilk zaman boyutu `timestamptz`, `timestamp`, `date`
  ya da tamsayı) zaman sütununa göre azalan okunuyor; eşitlik bozucu birincil anahtar (zaman sütunu hariç), anahtar
  yoksa öteki her sütunun metni (`CAST(... AS text) COLLATE "C"`). Anahtarsız tabloda eşit zamanlı satırların sırası
  sorgudan sorguya değişiyordu ve canlı test bir satırı kaybedip birini iki kez gösterdi; her sütunda eşit satırlar
  zaten aynı görünüyor. Zaman sütunu `timescaledb_information.dimensions`'tan, açmanın salt okunur işleminde bir
  savepoint altında okunuyor; okunamazsa nesne sıradan tablo gibi açılıyor. Uzantısı olmayan veritabanında her
  sıralamasız tablo açılışına bir katalog sorgusu ekleniyor.
  - Yanıta `time_order` (`column`, varsa `next`) ekleniyor. İmleç `{time, skip}`: sayfanın son satırının zamanı,
    sunucunun kendi metniyle (sorguya `CAST(zaman AS text)` sütunu ekleniyor ve ızgaradan çıkarılıyor; görüntülenen
    hücre biçimlendiği için geri okunamaz), ve o zamanla şimdiye kadar gösterilen satır sayısı. Sonraki sayfa
    `zaman <= $imleç ... LIMIT 51 OFFSET skip`; `skip` en fazla bir eşit zaman grubu kadar büyüyor.
  - İstekteki `after` yalnız sıralamasız açılışta geçerli; sıralama varsa, nesne hypertable değilse ya da imleç
    bozuksa istek reddediliyor. Dışa aktarma, MySQL ve SQL Server imleci reddediyor. İmleçsiz sayfa numarası
    (`page > 0`) eski `OFFSET` yoluyla ve `next` olmadan sunuluyor.
  - Uygulama imleçleri istekte sayfa başına bir yığında tutuyor ve yalnız istenen sayfanınkini gönderiyor; sayfayı
    0'a döndüren her kural değişikliği bu yüzden imleci de bırakıyor. Önceki, o sayfa için saklanan imleci kullanıyor.
    Zaman sütununun başlığında `↓` ve "En yeni önce" açıklaması görünüyor. Düzenleme ve içe aktarma sonrası yenileme
    yeni `time_order`'ı saklıyor.
  - `EXPLAIN ANALYZE` (2 milyon satır; imleç 1 milyon satır derinde, `OFFSET` aynı derinlikte):
    - haftalık chunk, sıkıştırılmamış: ilk sayfa 0,3 ms, imleç 0,07 ms, `OFFSET` 195 ms;
    - haftalık chunk, sıkıştırılmış: ilk sayfa 18 ms, imleç 37 ms (chunk açılıp sıralanıyor), `OFFSET` 123 ms;
    - saatlik chunk, 556 chunk (yarısı sıkıştırılmış): ilk sayfa 0,5 ms, imleç 1,6–3,5 ms, `OFFSET 500000` 84 ms;
    - 3000 chunk, 300 bin satır: ilk sayfa 0,3 ms, imleç 2 ms ama planlama 85 ms; `OFFSET 150000` 199 ms.
    İmlecin dışındaki chunk'lar çalışmıyor; zaman üzerinde hazır sıra ile artımlı sıralama kullanılıyor.
  - Zaman sütunu ızgaranın gösterdiği 32 sütunun dışındaysa sayfa yine açılıyor, yalnız başlıkta ok görünmüyor.
  - Protokol numarası (32) değişmedi: sürücü uygulamanın kendi dosyasının yanından çalıştırılıyor, ikisi hep aynı
    derlemeden geliyor; `timescale` bölümü eklenirken de değişmemişti.
  - Sıralama değişmeden kalırsa sayfa geçişleri arasında eklenen ya da silinen satırlar `OFFSET`'te olduğu gibi
    kaydırma yapabilir; imleç yalnız aynı zamanlı grubun içinde sayıyor.
- **Sorgu editörü.** `time_bucket`, `first`/`last` ve hyperfunction'lar için tamamlama; plan görünümünde hariç tutulan
  chunk'ların gösterilmesi.
  **Yapıldı:** `sql-catalog` yanıtına uzantı varsa `timescale: true` ekleniyor; uygulama o zaman PostgreSQL
  tamamlamasına TimescaleDB fonksiyonlarını ekliyor (`time_bucket`, `time_bucket_gapfill`, `locf`, `interpolate`,
  `first`, `last`, `histogram`, chunk, boyut ve politika fonksiyonları; `CALL` ile çağrılan prosedürler yok).
  `timescaledb_toolkit` hyperfunction'ları ayrı bir uzantı ve listede değil. Aynı sorgu artık uzantının şemalarını,
  chunk'ları ve sıkıştırılmış chunk'ları tamamlama tablolarına koymuyor (tamamlama şema listesi maddesi). Plan
  görünümü düz `EXPLAIN` metnini gösterdiği için TimescaleDB'nin "Chunks excluded during startup" satırı zaten
  görünüyor; canlı test bunu sınıyor. Planlama sırasında dışlanan chunk'lar planda hiç yer almıyor, sayıları
  gösterilmiyor.
- **Şema anlık görüntüsü ve migration.** Chunk'lar ve iç nesneler karşılaştırmanın dışında kalmalı; hypertable
  ayarları (chunk aralığı, sıkıştırma ayarları) şemanın parçası sayılmalı.
  **Yapıldı (chunk'lar):** uzantı veritabanında varsa şema adları (`native-schema-names`, anlık görüntünün
  `namespaces`'ı) uzantının sahip olduğu şemaları göstermiyor, anlık görüntü de nesne listesindeki chunk filtresini
  kullanıyor: chunk'lar ve sıkıştırılmış chunk'lar ne tablolarda ne 1000 nesnelik sınırda ne de şemanın tam
  okunabildiği denetiminde (`scope_complete`) sayılıyor. Filtre browse ile aynı iki parça (`TIMESCALE_SCHEMA`,
  `TIMESCALE_CHUNK`). Index adı çakışma listesi (`migration_relation_names`) chunk adlarını görmeye devam ediyor:
  onlar gerçek ilişkiler. Uzantısız veritabanında yanıt aynı, bir katalog sorgusu ekleniyor.
  - Migration bugün hypertable'a sütun eklemiyor: ekleme kanıtı kalıtımı olan her tabloyu reddediyor ve hypertable
    chunk'larının ebeveyni. Bu Go'dan kalma kural değişmedi.
  - TimescaleDB kendi olay tetikleyicilerini (`pg_event_trigger`) kuruyor, migration ise etkin olay tetikleyici
    görünce `event_triggers` ile duruyor. **Yapıldı (kullanıcı onayıyla):** tetikleyicinin kendisi ve çalıştırdığı
    fonksiyon `timescaledb` uzantısının üyesiyse (`pg_depend`, `deptype = 'e'`) sayılmıyor; bunu yalnız uzantının
    sahibi ayarlayabilir. Başka her etkin tetikleyici, TimescaleDB'nin fonksiyonunu çalıştıran bir kullanıcı
    tetikleyicisi bile, migration'ı yine durduruyor. Canlı test uzantılı veritabanında incelemenin ve uygulamanın
    geçtiğini, iki durdurma durumunu da sınıyor. Uzantısız veritabanında davranış aynı.
  - **Yapıldı (ayarlar):** anlık görüntüde her hypertable'a ek tanım yönleri (facet) ekleniyor:
    `timescale dimension <sütun>` (sıra, tür, sütun tipi, chunk aralığı ya da bölüm sayısı) ve
    `timescale compression` (açık/kapalı, `segment_by`, `order_by`); değerleri öteki yönler gibi SHA-256 özeti.
    Aynı ayarlı iki hypertable eşit, chunk aralığı değişen farklı görünüyor. Uygulama bilmediği yön adlarını
    karşılaştırmada "Tanım" bölümünde adıyla gösterdiği için uygulamada değişiklik gerekmedi. Politikalar
    (retention, sıkıştırma işleri) yön sayılmıyor; continuous aggregate'in tanımı hâlâ PostgreSQL'in görünüm tanımı
    (iç materialization adını içeriyor, bu yüzden iki şemadaki aynı aggregate farklı görünür).
- **Test.** Canlı testler Homebrew'un `timescaledb` paketini (`DATAFLECT_TEST_TIMESCALEDB` ile başka bir dizin)
  PostgreSQL'e kurmadan kullanıyor: geçici küme `extension_control_path` ve `dynamic_library_path` ile paketin kendi
  dizinlerini görüyor (PostgreSQL 18 gerekiyor), `shared_preload_libraries = 'timescaledb'` ve
  `timescaledb.telemetry_level = off` ile başlıyor. Paket yoksa test atlanıyor. Bu testler Go'da hiç olmayan davranışı
  sınadığı için kayıtlı Go yanıtlarıyla değil, sabit beklentilerle karşılaştırılıyor. Sabit beklentiler (chunk sayıları, varsayılan
  aralıklar) TimescaleDB 2.32.3 ile alındı. Testler PostgreSQL 18'i destekleyen ilk sürüm olan 2.23.0 ile de
  (kaynaktan derlenip `DATAFLECT_TEST_TIMESCALEDB` ile verilerek) geçiyor; chunk numaraları sürümler arasında
  değiştiği için testler chunk adını sabit yazmak yerine sunucudan soruyor.
  - Uygulama tarafında `timescale_views_read_a_real_server_through_the_real_driver`, pencere açmadan uygulamayı gerçek
    sürücüyle gerçek bir sunucuya bağlıyor: ağaçtaki işaretler, en yeni önce ilk sayfa, Sonraki/Önceki ve yapı
    görünümü. `DATAFLECT_TEST_TIMESCALE_LIVE` (`kullanıcı@127.0.0.1:port veritabanı`), `DATAFLECT_TEST_TIMESCALE_CA`
    (TLS sunucusunun CA dosyası) ve `DATAFLECT_TEST_TIMESCALE_PASSWORD` verilmezse hiçbir şey yapmıyor. Beklenen veri:
    `public.metrics (ts timestamptz NOT NULL, device int, value float8)`, 1 günlük chunk'lar,
    `'2026-01-01 00:00+00' + x dakika` (x = 0..9999, `device = x % 4`), `device` ile segmentlenmiş sıkıştırma ve
    `2026-01-05`'ten eski 4 chunk sıkıştırılmış; `metrics_hourly` saatlik continuous aggregate; `public.plain` tablosu.

## Kitaplıklar

- PostgreSQL: `tokio-postgres` ve `tokio-rustls`. Projede rustls 0.23 ve tokio 1.54 zaten var.
- MySQL ve MariaDB: **kendi protokol istemcimiz** (`crates/driver/src/mysql/`), go-sql-driver v1.10.2'nin Dataflect'in
  kullandığı alt kümesinin çevirisi. `mysql_async` 0.37 incelendi ve bırakıldı: kendi `rustls::ClientConfig`'ini
  webpki köklerinden kuruyor (Go sistem köklerini kullanıyor; `tls.rs` ve `identity::Presenter` takılamıyor),
  akışı yalnızca TCP ya da Unix soketi (SSH `-W` borusu verilemiyor), bağlanırken `@@max_allowed_packet` ve
  `@@wait_timeout` sorguları atıyor ve `prefer_socket` ile 127.0.0.1'de Unix soketine geçebiliyor. Yamalamak
  kütüphanenin çoğunu yeniden yazmak demekti. Kendi istemcimiz Go ile aynı yetenek bayraklarını, bağlantı
  özniteliklerini, kimlik doğrulama eklentilerini, metin/ikili protokol seçimini ve değer baytlarını kullanacak.
- SQL Server: kendi TDS istemcimiz (`tds.rs`); `tiberius` gerekmedi.
- SQLite: zaten kullanılan `rusqlite`; uygulamanın yerel SQLite kodu `crates/database` içinde.

Yeni her bağımlılık `deny.toml` denetiminden geçmeli ve `THIRD_PARTY_CRATES.md`'ye eklenmeli.
