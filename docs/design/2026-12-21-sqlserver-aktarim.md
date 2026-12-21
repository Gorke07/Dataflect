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
4. **Tarama, yoklama ve SQL Server'dan SQL Server'a veri aktarımı.** Bu aşamada uygulamanın aktarım günlüğü de SQL Server'ı tanımalı, çünkü `recovery_engine()` bugün SQL Server için `None` döndürüyor.

## Doğrulama

Go sürümünde SQL Server için bu işlemlerin karşılığı yok, yani karşılaştırılacak kayıtlı bir yanıt da yok. Bu yüzden SQL Server testleri, mevcut SQL Server yazma testlerindeki gibi sonucu doğrudan veritabanında denetliyor. PostgreSQL ve MySQL'in kayıtlı Go yanıtları değişmemeli.
