# SQL Server içe aktarma ve veri aktarımı

Tarih: 2026-12-21

Bu belge yol planının 1. adımının son parçası. İçe aktarma ve veri aktarımı bugün yalnız PostgreSQL ve MySQL'de var. İkisi de toplu bir kopyalama değil, gözden geçirilen ve kanıtlanan satır yazmaları:

- **İçe aktarma:** CSV ya da JSON Lines belgesinden satırlar. Sınırlar 16 MiB, 10.000 satır ve 512 alan. İnceleme belgenin, hedefin ve sütunların özetini çıkarır; uygulama bu özeti yeniden hesaplar.
- **Veri aktarımı:** aynı motordaki iki tablo arasında en çok 50 satır. Kaynak satırların sürümleri, kullanıcının gördüğüyle karşılaştırılır.

Sürücü tarafındaki karşılığı yaklaşık 5.500 satır, uygulama tarafındaki yaklaşık 5.300 satır. Bu yüzden iş dört aşamada geliyor.

## Aşamalar

1. **İçe aktarma: inceleme, önizleme ve uygulama** (`native-import-inspect`, `native-import-preview`, `native-import-apply`). Sürücüde yapılıyor. CSV ve JSON Lines ayrıştırıcıları ile özet ortak kod. SQL Server'a özgü olanlar:
   - tablo kanıtı;
   - değerlerin bağlanması: yalnız tam yazılabilen türler, yani tamsayılar, `bit`, `decimal`/`numeric` ve `nvarchar(1..4000)`, SQL yazmadaki gibi;
   - tek satırlık parametreli `INSERT`.

   Yazma izni yalnız yönetilen makine politikasının tam kuralıyla veriliyor (`policy::sqlserver_row_write`). Politika bağlanmadan önce, ilk yazmadan önce ve commit'ten önce okunuyor. Uygulama `SET XACT_ABORT ON` ile serializable bir transaction açıyor ve tabloyu `TABLOCKX,HOLDLOCK` ile kilitliyor. Her `INSERT` tam bir satır eklemeli.
2. **Uygulamada içe aktarma.** Uygulamanın SQL Server istek kapısı (`validate_wire`) içe aktarma isteklerini kabul etmeli. İstek kurucusu, politika (`allows_sql_write`) ve arayüz kapıları SQL Server'ı tanımalı.
   Sürücüde bitti (`4ed1b31`). Uygulamada da bitti: kapı yalnız `csv`/`jsonl` belgelerini, salt okunur inceleme ve önizlemeyi, yazılabilir uygulamayı ve doğrudan bağlantıyı kabul ediyor. Politika için SQL Server'a özgü kapılar kullanılıyor. Testler gerçek istekleri kapıdan geçiriyor; kapı düzeltmesi geri alınınca testler başarısız oluyor. Uçtan uca arayüz testi sahte sürücüyle çalışıyor; gerçek bir SQL Server'a karşı arayüz akışı denenmedi.

3. **SQL Server veri anlık görüntüsü** (`native-data-snapshot`): hücre özetleri, satır sürümleri ve düzen özeti. Salt okunur. Veri karşılaştırmasının temeli bu.
   Sürücüde ve uygulamada bitti (`sqlserver_data.rs`). Okuma, katalogdan önce tabloyu bir transaction içinde paylaşımlı kilitle (`TABLOCK,HOLDLOCK`) kilitliyor. Böylece satırlar, sütunlar ve düzen aynı durumu anlatıyor; yazanlar en çok bir sınırlı okuma (10.001 satır, 32 MiB, 30 saniye) boyunca bekliyor. SNAPSHOT yalıtımı her veritabanında açık olmayabildiği ve metadata'yı sürümlemediği için kullanılmadı. Hücreler PostgreSQL'in tür kodlamasıyla, saklanan değerin tam haliyle özetleniyor: `nvarchar` sıkı UTF-16 çözümüyle; `varchar` kod sayfasından Unicode'a, ama yalnız aynı baytlara geri dönüyorsa; tarih ve saatler sondaki sıfırlar olmadan ISO metniyle, `datetimeoffset` ofsetiyle. `text`/`ntext`/`image`, `xml`, `sql_variant` ve CLR türleri `unsupported_type`. Anahtarlar bayt bayt karşılaştırılıyor: büyük-küçük harf duyarsız bir harmanlamada `'a'` ile `'A'` ayrı satır sayılıyor. Uygulamada karşılaştırma yalnız iki tam anlık görüntüyle çalışıyor. Sınırı aşan tablo taramaya düşmüyor, sınır hatası gösteriliyor. Aktarım önerilmiyor ve aktarım günlüğüne bakılmıyor; bunlar 4. aşamada geliyor.
4. **Tarama, yoklama ve SQL Server'dan SQL Server'a veri aktarımı.** Bu aşamada uygulamanın aktarım günlüğü de SQL Server'ı tanımalı, çünkü `recovery_engine()` bugün SQL Server için `None` döndürüyor.
   Durum (tarama ve yoklama bitti; aktarım henüz yok):
   - `native-data-scan` ve `native-data-probe` sürücüde ve uygulamada çalışıyor. Anahtar yalnız tam olarak `tinyint`, `smallint`, `int` veya `bigint` olan tek ya da bileşik tamsayı sütunları; metin, UUID, ondalık ve takma tür anahtarları `unsupported_key`. Sayfalar ve yoklamalar anlık görüntünün değerlerini, sürümlerini ve düzen özetini aynen veriyor (canlı testte doğrulandı).
   - Okuma tek bir serializable transaction'da. Yalnız okunan anahtar aralıkları ve aralardaki boşluklar kilitleniyor; tablonun tamamı kilitlenmiyor, dolayısıyla aralık dışındaki satırlara yazmak beklemiyor. Tablo üzerinde şema kararlılığı alınıyor, yani DDL transaction bitene kadar bekliyor. Bir sayfa en çok 1.025 satır okuyor ve 30 saniye bütçesiyle sınırlı; kilit alınamazsa (`LOCK_TIMEOUT` 4 s) tablo `target_unavailable`.
   - Uygulamada sayfalı karşılaştırma SQL Server'da açık. Sayfalar düzen özeti taşımıyor, bu yüzden aktarım önerilmiyor ve günlüğe bakılmıyor.
   - Aktarım (`native-data-transfer`), aktarım günlüğü ve kurtarma henüz yok. Sürücü SQL Server için aktarımı kabul etmiyor, uygulama kapısı aktarım isteğini reddediyor ve arayüz aktarım sunmuyor.

## Doğrulama

Go sürümünde SQL Server için bu işlemlerin karşılığı yok, yani karşılaştırılacak kayıtlı bir yanıt da yok. Bu yüzden SQL Server testleri, mevcut SQL Server yazma testlerindeki gibi sonucu doğrudan veritabanında denetliyor. PostgreSQL ve MySQL'in kayıtlı Go yanıtları değişmemeli.
