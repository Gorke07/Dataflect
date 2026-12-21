# CockroachDB

Tarih: 2026-12-22

CockroachDB yeni bir motor olarak eklendi. Sürücüde motorun adı `cockroach`, uygulamada `Engine::Cockroach`.
Bu ilk sürümde motor yalnız okuyor.

CockroachDB, PostgreSQL'in kablo protokolünü konuşuyor. Bu yüzden bağlantı, TLS ve kimlik doğrulama PostgreSQL koduyla yapılıyor.
Katalog SQL'i ise yalnız CockroachDB'de canlı doğrulandığı yerde paylaşılıyor; gerisi CockroachDB için ayrıldı (`crates/driver/src/cockroach.rs`).

## Sürüm ve motor denetimi

- Desteklenen aralık: v25.0.0 ≤ sürüm < v26.0.0. Canlı olarak yalnız v25.4.24 denendi (`cockroachdb/cockroach:latest-v25.4`).
- Motor, sunucunun girişte gönderdiği `crdb_version` parametresinden anlaşılıyor. Bunun için ek bir sorgu çalışmıyor.
- Aralık dışındaki bir CockroachDB `unsupported_server_version` ile reddediliyor.
- Motorla sunucu uyuşmazsa istek `engine_mismatch` ile reddediliyor. Bu iki yönde de geçerli:
  - PostgreSQL motoruyla bir CockroachDB sunucusuna bağlanmak;
  - CockroachDB motoruyla bir PostgreSQL sunucusuna bağlanmak.

  Denetim bağlantı kurulur kurulmaz yapılıyor, yani yazma yolları da dahil hiçbir PostgreSQL yolu CockroachDB'de çalışmıyor.
  Uygulama bu durumda kullanıcıya doğru motoru seçmesini söylüyor.
- `NATIVE_PROTOCOL_VERSION` değişmedi (32). Eski bir sürücü `cockroach` motorunu zaten tanımadığı için isteği reddediyor.

## Desteklenen işlemler

Bağlantı salt okunur, doğrudan ve doğrulanmış TLS üzerinden kuruluyor; parola ile giriş yapılıyor. Desteklenen işlemler:

- `verify-profile`, `objects`, `lookup-object`, `search-objects`, `sql-catalog`
- `open-object`: sayfalama, sıralama, süzme ve arama
- `query` ve `explain`
  - Parametreler (`{{ad}}`) destekleniyor.
  - İmleçteki deyimi okumak desteklenmiyor: uygulama yalnız çalıştırılacak deyimi gönderiyor.
  - EXPLAIN çıktısı `info` sütununda metin satırları olarak gösteriliyor; görsel plan yok.
- `relation-structure` ve `object-relationships` (ER diyagramı)
- `native-export-csv` ve `native-export-jsonl`: tablo, görünüm, materialized view ve sorgu sonucu

CockroachDB'ye özgü davranışlar:

- `crdb_internal` şeması listelerde, aramada ve tamamlamada görünmüyor.
- Birincil anahtarsız bir tablonun gizli `rowid` sütunu ızgarada görünmüyor; süzülemiyor, aranamıyor, sıralanamıyor. Sayfalar yine de bu anahtara göre sıralanıyor, böylece satırlar sayfalar arasında kaybolmuyor ya da tekrarlanmıyor.
- Yapı görünümü gizli sütunları "Gizli" diye işaretliyor.
- Hesaplanan sütunlar "generated" olarak görünüyor. Dizin yöntemleri `prefix` ve `inverted` olarak gösteriliyor.
- Görünümlerde `pg_get_serial_sequence` hata verdiği için bu fonksiyon yalnız tablolarda çağrılıyor.

## Hata eşlemesi

- `40001 restart transaction` hatası `transaction_retry` olarak bildiriliyor. Sürücü hiçbir şeyi kendi başına yeniden denemiyor; kullanıcı isteği yeniden çalıştırıyor.
- PostgreSQL'in `40001` metinleri eskisi gibi `failed` olarak kalıyor.
- CockroachDB'nin deyim zaman aşımı metni `timeout` olarak eşleniyor.

## Reddedilenler ve nedenleri

Hem sürücü (`native_cockroach`, `run_cockroach`) hem uygulama (`validate_cockroach_wire`) bunları reddediyor. Arayüzde de gösterilmiyorlar.

- **Satır düzenleme ve SQL yazma.** PostgreSQL'in yazma yolu `LOCK TABLE`, PostgreSQL'e özgü katalog denetimleri ve politika motor adları kullanıyor. CockroachDB'nin serializable işlemlerinde yeniden deneme davranışı da ayrıca tasarlanmalı.
- **Yedekleme ve geri yükleme.** CockroachDB'nin kendi `BACKUP` komutu var; `pg_dump` kullanılamıyor.
- **İçe aktarma, aktarım, taşıma, veri ve şema karşılaştırma, şema anlık görüntüsü, veri tarama.** Hepsi yazma yoluna ya da canlı doğrulanmamış katalog SQL'ine dayanıyor.
- **SQL betiği, SQL denetimi (`diagnose-query`), oturum etkinliği.** CockroachDB'de doğrulanmadılar.
- **SSH, istemci sertifikası, şifresiz bağlantı.** CockroachDB'de canlı denenmedi.
- **Kurtarma işleri.** Kurtarma motoru yok (`recovery_engine` → `None`).

## Açık konular

- Enum sütunu olan bir sorguda `40001` hatası, istemcinin tür sorgusu aynı işlemin içinde çalıştığı için `25P02` olarak dönüyor. Bu yüzden `failed` olarak bildiriliyor. Bu durumda da yeniden deneme yapılmıyor.
- v25.4 dışındaki v25 sürümleri canlı denenmedi.

## Testler

- `crates/driver/tests/live_cockroach.rs` gerçek bir konteyner kullanıyor ve şu durumları sınıyor:
  - desteklenen her işlem;
  - motor uyuşmazlığı;
  - yanlış CA ile `tls_failed`;
  - zaman aşımı;
  - `transaction_retry` (`inject_retry_errors_enabled` ile);
  - reddedilen istekler.
- `live_postgres.rs` ters yöndeki uyuşmazlığı sınıyor.
- Uygulama tarafında:
  - gerçek istek kurucuları `validate_wire`'dan geçiriliyor;
  - sürücünün gerçek yanıtları uygulamanın denetimlerinden geçiriliyor;
  - sahte sürücüyle bir masaüstü akışı çalıştırılıyor.
