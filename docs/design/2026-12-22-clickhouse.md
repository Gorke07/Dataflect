# ClickHouse

Tarih: 2026-12-22

ClickHouse yeni bir motor olarak eklendi. Sürücüde motorun adı `clickhouse`, uygulamada `Engine::ClickHouse`.
Bu ilk sürümde motor yalnız okuyor.

## Protokol

- Sürücü ClickHouse'un HTTPS arayüzünü kullanıyor (varsayılan bağlantı noktası 8443). Düz HTTP ve yerel (9000) protokol kullanılmıyor.
- TLS, diğer motorlar gibi `tls.rs` ile kuruluyor: profilin CA'sı (yoksa sistem güven deposu) ve ana makine adı doğrulanıyor.
- HTTP istemcisi projeye ait ve küçük (`crates/driver/src/clickhouse_http.rs`); yeni crate eklenmedi.
  - Bağlantı başına tek istek (`Connection: close`). Her işlem birkaç istek atıyor; bağlantıyı yeniden kullanmak, yarım okunmuş bir yanıtın bir sonraki isteğe karışma riskini getirirdi. Ayrıca bağlantıyı kapatmak sunucudaki sorguyu durdurmanın tek yolu.
  - `Content-Length` ve `chunked` yanıtlar okunuyor; ikisi birden, ikisi de yoksa, chunk uzantısı ya da trailer varsa yanıt reddediliyor.
  - Başlık en çok 16 KiB / 64 satır; gövde ve satır boyutu sınırlı. Yönlendirme, vekil sunucu ve sıkıştırma yok.
  - Zaman sınırları sürücünün mevcut bütçelerinden geliyor (işlem başına 12 s, tamamlama 2 s, dışa aktarma 90 s; bağlantı 5 s).
- Kullanıcı ve parola `X-ClickHouse-User` / `X-ClickHouse-Key` başlıklarında gidiyor, asla URL'de değil. Denetim karakteri içeren değerler istek gönderilmeden reddediliyor.

## Salt okunurluk

- Her istek URL ayarları arasında en sonda `readonly=1` taşıyor. Sunucu bu durumda her yazmayı, DDL'i ve **ayar değiştirmeyi** reddediyor; böylece bir deyim `SETTINGS` ile sınırları ya da çıktı biçimini değiştiremiyor. `readonly=2` ayar değiştirmeye izin verdiği için seçilmedi.
- Sürücünün kendi deyim denetimi de korunuyor (yalnız `SELECT`/`WITH`/`SHOW`/`EXPLAIN`…). ClickHouse SQL'i için MySQL lekseri (ters bölü kaçışları açık) kullanılıyor; farklı okunan metin yalnız reddedilmeye yol açıyor.
- Her işlem önce `SELECT version(), getSetting('readonly')` çalıştırıyor: sürüm denetleniyor ve `readonly` gerçekten `1` değilse işlem duruyor.
- Diğer ayarlar: `max_execution_time` (bütçenin 2 s altı), `wait_end_of_query=1` (hata, satırların arasına yazılmak yerine HTTP hatası olarak geliyor), `cancel_http_readonly_queries_on_client_close=1` (bağlantı kapanınca sorgu sunucuda da duruyor), önizleme ve dışa aktarmada `max_result_rows` + `result_overflow_mode=break`. `KILL QUERY` kullanılmıyor.

## Değerlerin kesinliği

- Çıktı biçimi `JSONCompactEachRowWithNamesAndTypes`; 64 bit ve üstü tamsayılar, Decimal'ler, NaN/sonsuz metin olarak geliyor; Decimal'ler sondaki sıfırlarıyla (`12.50`); `DateTime`/`DateTime64` ISO 8601 UTC (`2024-02-29T10:00:00.123Z`).
- RowBinary yerine JSON seçildi: her tür için ayrı ikili çözücü gerekmiyor, iç içe türler (Array, Map, Tuple, JSON) olduğu gibi JSON metni olarak gösterilebiliyor.
- ClickHouse String değerlerini UTF-8 olarak doğrulamadan yazdığı için JSON bayt düzeyinde okunuyor (`clickhouse_values.rs`); UTF-8 olmayan değerler `blob` olarak gösteriliyor, JSON Lines'ta `$binary`, CSV'de dışa aktarma başarısız oluyor.
- Sunucunun yanıtı ClickHouse başlıklarını (gönderilen `query_id` ya da hata kodu) taşımıyorsa `not_clickhouse`; istenen biçimde değilse (deyim `FORMAT …` içeriyorsa) `failed`.

## Sürüm

- Yalnız 25.8 LTS serisi kabul ediliyor (25.8.x). Canlı olarak 25.8.33.6 denendi (`clickhouse/clickhouse-server:25.8`). Diğer sürümler, 25.3 LTS dahil, `unsupported_clickhouse_version` ile reddediliyor. Bu ret yalnız birim testiyle sınandı; başka sürümün imajı kullanılmadı.

## Desteklenen işlemler

Bağlantı salt okunur, doğrudan, doğrulanmış TLS ve parola ile kuruluyor.

- `verify-profile`, `objects`, `lookup-object`, `search-objects`, `sql-catalog`
  - ClickHouse'ta şema yok; MySQL'deki gibi veritabanı uygulamanın şeması. Varsayılan veritabanı `default`.
  - Listelenenler: tablo, görünüm, materialized view, sözlük (`dictionary`). `system`, `INFORMATION_SCHEMA`, geçici tablolar, `.inner*` tabloları ve LiveView/WindowView listelenmiyor.
- `open-object`: sayfa numarasıyla sayfalama, sıralama, süzme ve arama.
  - ClickHouse tablolarında benzersiz anahtar olmayabilir. Sayfalar kullanıcının sıralamasından sonra sıralama anahtarının düz sütunlarına, ardından sıralanabilen diğer tüm görünür sütunlara göre sıralanıyor. Veri değişmedikçe satırlar sayfalar arasında kaybolmuyor ya da tekrarlanmıyor; yalnız sıralanabilen tüm sütunları eşit olan satırlar yer değiştirebiliyor. Birleştirmeler (ör. ReplacingMergeTree'nin eski satırı atması) sayfaları kaydırabiliyor.
  - `_part`/`_part_offset` kullanılmıyor: birleştirmelerde değişiyorlar.
  - Bedel: sıralama anahtarındaki ifadeler (ör. `toDate(ts)`) sıralamaya alınmadığı için ve `ORDER BY tuple()` tablolarda, görünümlerde, materialized view'larda her sayfa tüm satırları sıralıyor. Çok büyük nesnelerde sayfa `timeout` ile bitebilir; bu durumda bir süzgeç ya da SQL sorgusu kullanılmalı.
  - Map, JSON, Object, Dynamic, Variant sütunlarına göre sıralanmıyor. MATERIALIZED, ALIAS ve EPHEMERAL sütunlar `SELECT *` içinde olmadığı için ızgarada görünmüyor, süzülemiyor.
  - Süzme ve arama, değerin ızgarada görünen metnine bakıyor (Decimal ölçeğiyle, zaman UTC ISO, iç içe türler JSON).
- `query` ve `explain`: parametreler (`{{ad}}`) sunucu tarafında tipli sorgu parametresi olarak bağlanıyor, metne eklenmiyor. EXPLAIN metin satırları `explain` sütununda gösteriliyor.
- `relation-structure`: sütunlar, türler, varsayılanlar (DEFAULT/MATERIALIZED/ALIAS), birincil anahtar ve veri atlama dizinleri, görünüm sorgusu ve ClickHouse bölümü (tablo motoru, sıralama/birincil/bölümleme/örnekleme anahtarları, sütun kodekleri).
  - CHECK kısıtları yalnız CREATE metninde durduğu için okunmuyor; kısıt bölümü ClickHouse'ta gösterilmiyor.
  - `system.data_skipping_indices` ayrı yetki istiyor; yetki yoksa dizin listesi "eksik" olarak işaretleniyor.
- `native-export-csv` ve `native-export-jsonl`: tablo, görünüm, materialized view, sözlük ve sorgu sonucu.

## Hata eşlemesi

Yalnız ClickHouse'un sayısal hata koduna bakılıyor; sunucu metni sürücüden çıkmıyor.

- 516, 192, 193, 194 → `authentication_failed`; 497, 164, 452, 195 → `permission_denied`; 62 → `syntax_error`; 159, 160 → `timeout`; 394 → `cancelled`; 81 (bilinmeyen veritabanı) → `connection_failed`; diğerleri → `failed`.

## Reddedilenler

Sürücü (`native_clickhouse`, `run_clickhouse`) ve uygulama (`validate_clickhouse_wire`) bunları reddediyor; arayüzde gösterilmiyorlar.

- Yazma, satır düzenleme, SQL yazma, içe aktarma, aktarım, taşıma, veri/şema karşılaştırma, şema anlık görüntüsü, veri tarama.
- Yedekleme/geri yükleme ve kurtarma işleri (`recovery_engine` → `None`).
- SQL betiği, `diagnose-query`, oturum etkinliği, imleçteki deyimi okumak.
- `object-relationships`: ClickHouse'ta yabancı anahtar yok; ER diyagramı ve yabancı anahtar izleme gösterilmiyor.
- SSH ve istemci sertifikası: ClickHouse'ta denenmedi.

## Uygulama

- Etiket "ClickHouse", varsayılan bağlantı noktası 8443, `supports_full_workspace` false. URL şemaları `clickhouse://` ve `clickhouses://` (ikisi de HTTPS).
- SQL düzenleyici, tamamlama ve satır kopyalama MySQL lehçesini kullanıyor (ters tırnaklı adlar, ters bölü kaçışları). ClickHouse adları büyük/küçük harfe duyarlı. Fonksiyon tamamlaması MySQL'in fonksiyonlarını öneriyor, ClickHouse'unkileri değil.
- "SQL olarak aç" (ızgaradan SELECT taslağı) ClickHouse'ta sunulmuyor: MySQL taslağındaki `CAST(NULL AS CHAR)` ClickHouse'ta hata veriyor.
- Profil kataloğu sürümü 8, temizlik günlüğü sürümü 4: eski sürümler ClickHouse profili içeren kataloğu bütünüyle reddediyor.

## Testler

- `clickhouse_http.rs` ve `clickhouse_values.rs` birim testleri: chunked, büyük başlık/gövde, bozuk yanıt, sessiz sunucuda zaman aşımı, her türün kesinliği.
- `crates/driver/tests/live_clickhouse.rs`: kendi CA'sıyla TLS kurulan bir 25.8 konteyneri; desteklenen her işlem, MergeTree (sıralama anahtarlı ve `ORDER BY tuple()`), ReplacingMergeTree, görünüm, materialized view, sözlük, tüm türler; yazma yetkili bir kullanıcıyla salt okunurluk (sürücünün denetimi; aynı kullanıcı `readonly=1` ile INSERT/CREATE/ALTER/SYSTEM/OPTIMIZE/SET denediğinde sunucunun 164 READONLY hatası; `query_log`'da her isteğin `readonly=1` taşıdığı); alt sorgu satırlarının sonuç sınırına takılmadığı; iptalde (SIGTERM) sorgunun sunucudan hemen kalktığı; yanlış CA; zaman aşımı; ClickHouse olmayan bir HTTPS sunucusu.
- Uygulama: gerçek istek kurucuları `validate_wire`'dan, sürücünün gerçek yanıtları uygulama denetimlerinden geçiriliyor; sahte sürücüyle masaüstü akışı çalıştırılıyor.
