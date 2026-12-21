# SQL Server'a SQL yazma

Tarih: 2026-12-21

Yol planının 1. adımının ilk parçası: SQL Server'da, PostgreSQL ve MySQL'deki gibi tek bir INSERT, UPDATE ya da DELETE'i önce gözden geçirip sonra uygulamak.
İşlemler aynı: `native-sql-write-review` ve `native-sql-write-apply`. Dil bilgisi de aynı: tek tablo, `ad = değer` atamaları, `AND` ile bağlanmış eşitlik ve `IS [NOT] NULL` koşulları.

## Yazma izni (karar)

SQL Server'da yazma izni hücre düzenlemeyle aynı sıkılıkta. İzni yalnız makinenin yönetilen ve sınıflandıran politikasındaki tam bir kural verir (`policy::sqlserver_row_write`).
MySQL ve PostgreSQL'in daha gevşek kuralı (`policy_allows`) SQL Server'da kullanılmıyor.

- Gözden geçirme de politika ister, hücre düzenlemede olduğu gibi. Politika yoksa istek sunucuya hiç bağlanmadan `policy_denied` ile döner.
- Uygulama, politikayı yazmadan hemen önce ve commit'ten hemen önce yeniden okur.
- Uygulama arayüzünde SQL yazma düğmesi SQL Server bağlantısında yalnız `allows_sqlserver_row_write` doğruysa görünür. Kayıtlı profil yetkisi de `with_current_sqlserver_row_profile` ile alınır.

Bu karar sonradan gevşetilebilir. Gevşetmek, SQL Server'a yazabilen kişi kitlesini genişletir, bu yüzden ayrı bir karar ister.

## Reddedilen tablolar

Tablo, hücre düzenlemenin tablo kanıtından geçmek zorunda. Şunlardan biri varsa `unsupported_target` döner:

- tetikleyici, foreign key (giden ya da gelen), check kısıtı, hesaplanan sütun, satır güvenliği koşulu, şemaya bağlı bağımlı nesne;
- birincil anahtarın olmaması;
- bellek içi, temporal, ledger, graph, external ya da FileTable tablo, çoğaltma ya da CDC altındaki tablo;
- salt okunur ya da gecikmeli dayanıklılıklı veritabanı.

Sütunlar iki gruba ayrılır.

Değeri tam okunup tam yazılabilen türler: bunlara değer atanabilir ve eşitlik koşulunda kullanılabilirler.

- `tinyint`, `smallint`, `int`, `bigint`;
- `bit`;
- `decimal` ve `numeric`;
- `nvarchar(1..4000)`;
- `rowversion` (yalnız okunur, atanamaz).

Yalnız parmak izi alınan türler: satır özetine saklandıkları baytların SHA-256'sı ile girerler. Bu yüzden gözden geçirmeden sonra değişirlerse uygulama çakışma verir. Onlara değer atanamaz, eşitlik koşulunda kullanılamazlar, yalnız `IS [NOT] NULL` ile sınanabilirler. Bu gruba girenler:

- `uniqueidentifier`, `date`, `time`, `datetime2`, `datetimeoffset`, `smalldatetime`, `datetime`;
- `real`, `float`, `money`, `smallmoney`;
- `varchar`, `char`, `nchar`, `nvarchar(max)`, `varbinary`, `binary`, `xml`;
- takma türler (alias types).

Parmak izi alınamayan türler tabloyu reddettirir: `text`, `ntext`, `image`, `sql_variant` ve CLR türleri. Gizli, şifreli, maskeli ve seyrek sütunlar da tabloyu reddettirir.

## Reddedilen ifadeler

- Kimlik (identity) ya da `rowversion` sütununa değer atamak reddedilir. Birincil anahtarı identity olan tabloya INSERT bu yüzden yapılamaz.
- UPDATE birincil anahtar ya da dizinli bir sütunu değiştiremez.
- INSERT, birincil anahtarın tamamını ve varsayılanı olmayan her NOT NULL sütunu vermeli.
- Değer sütuna tam sığmalı, yuvarlama yapılmaz. Örneğin `decimal(9,2)` sütununa `1.005` reddedilir, `5` ise `5.00` olarak gider.
- Bir ifade en çok 50 satırı etkileyebilir.

Sütun ve tablo adları büyük-küçük harfe duyarlı eşleşir: `id` sütunu için `WHERE Id = 1` yazılırsa `unsupported_target` döner.

T-SQL söz dizimi: adlar `[ad]` biçiminde yazılır (`]]` bir `]` demek), metin `N'...'` ya da `'...'` olabilir. Çift tırnaklı ad ve `0x` ikili değer kabul edilmez.

## Nasıl kanıtlanıyor

Gözden geçirme:

1. Tablo kanıtını okur.
2. İfadeyi derler. Her değer, sütunun kendi türüne `CONVERT` ile çevrilmiş bir parametre olarak gider.
3. Eşleşen satırların tam değerlerini okur: metin UTF-16 baytları, decimal metni olarak.
4. Tablo kanıtını yeniden okur ve aynı olduğunu doğrular.
5. Hepsini özetler (digest). Özete bağlantı, sertifika, SQL, parametreler, tablo kanıtı, derlenmiş ifade ve satırlar girer.

Uygulama:

1. `XACT_ABORT` ile serializable bir işlem açar.
2. Tabloyu `TABLOCKX,HOLDLOCK` ile kilitleyerek aynı kanıtı ve satırları yeniden okur.
3. Özet gözden geçirmedekiyle aynı değilse çakışma (`conflict`) döner.
4. İfadeyi çalıştırır. Etkilenen satır sayısı gözden geçirmedeki sayı değilse çakışma döner.
5. İşlemin commit edilebilir durumda olduğunu doğrular ve politikayı yeniden okur.
6. Commit eder. Commit'in sonucu bilinmiyorsa `commit_unconfirmed` döner.

Tetikleyiciler reddedildiği için etkilenen satır sayısı güvenilir.

## Testler

- Birim testleri: söz dizimi, derleme, reddedilen ifadeler, yuvarlamasız decimal.
- Canlı testler, gerçek SQL Server 2022'ye karşı (`live_sqlserver`, `test-machine-policy` özelliğiyle):
  - politika yokken red;
  - UPDATE, parametreli INSERT ve DELETE;
  - gözden geçirmeden sonra değişen satırda çakışma ve sahte özette çakışma;
  - 50 satır sınırı;
  - tetikleyicili, identity anahtarlı, `sql_variant` sütunlu ve yetkisiz tablonun reddi;
  - çok türlü bir tabloda yazma, ve parmak izi alınan bir sütun (datetime2, nvarchar(max), xml, float, nchar) gözden geçirmeden sonra değişince çakışma.
- PostgreSQL ve MySQL'in SQL yazma testleri değişmeden geçiyor. Ayrıştırıcıya SQL Server söz dizimi eklendi, öteki iki dilin yolu aynı kaldı.

## Sıradakiler

Migration ve aktarım planın öngördüğünden büyük:

- SQL Server için bir şema anlık görüntüsü modülü yok. MySQL'de bunu `mysql_schema.rs` ve `mysql_migration.rs` yapıyor.
- Aktarım, içe aktarma hedefi üzerine kurulu ve o da yalnız PostgreSQL ile MySQL'de var.
