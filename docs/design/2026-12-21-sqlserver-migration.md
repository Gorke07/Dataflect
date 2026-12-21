# SQL Server şema anlık görüntüsü ve migration

Tarih: 2026-12-21

Yol planının 1. adımının ikinci parçası. PostgreSQL ve MySQL'deki migration şunu yapar: kaynak şemadaki bir tablonun sonuna eklenmiş sütunları, hedefteki aynı tabloya ekler. Bunu yalnız iki anlık görüntü başka hiçbir farkın olmadığını kanıtladığında yapar. SQL Server'da bu yapı hiç yoktu. Kapsamı büyük olduğu için dört aşamada geliyor.

## Aşamalar

1. **Sürücüde şema anlık görüntüsü** (`native-schema-snapshot`). Bu belgeyle birlikte geldi.
2. **Uygulamada şema görüntüsü ve karşılaştırma.** Bugün uygulama SQL Server'ı şu dosyalarda reddediyor ya da `panic!` ile duruyor:
   - `driver_schema.rs`;
   - `schema_compare.rs` (1311. satırda `panic!`);
   - `schema_compare_model.rs`, `schema_apply.rs`, `schema_migration_preview.rs`;
   - `postgres.rs` (varsayılan şema SQL Server için `dbo` olmalı).
3. **Sürücüde migration:** append kanıtı ve `native-migration-review/apply`. Yalnız nullable, varsayılansız sütunlar ekleniyor: `ALTER TABLE … ADD … NULL`, SQL Server'da yalnız meta veri değişikliği. Yazma izni SQL yazmadakiyle aynı sıkılıkta (`policy::sqlserver_row_write`).
4. **Uygulamada migration önizlemesi ve uygulama.** Bitti.

## Anlık görüntü (1. aşama)

Anlık görüntü bir şemanın tablolarını ve görünümlerini anlatır: sütunlar, birincil anahtar sırası ve foreign key'ler. Öteki bütün tanımlar `facets` içinde SHA-256 özeti olarak yer alır:

- `object definition`: görünümde tanım metni. Tabloda kilit yükseltme, bellek içi, temporal, ledger, CDC, çoğaltma, satır içi metin ayarları, veri alanı (filegroup ya da bölümleme şeması) ve bölüm sıkıştırması.
- `index <ad>`: tür, benzersizlik, filtre, doldurma oranı, kilit ayarları ve sıralı anahtar ve include sütunları.
- `constraint <ad>`: check kısıtları (etkin olup olmadığı ve güvenilirliği dahil) ve varsayılan kısıtlar.
- `trigger <ad>`: etkin olup olmadığı, INSTEAD OF olup olmadığı ve tanımı.
- `foreign key <ad>`: etkin olup olmadığı ve güvenilirliği. Anahtarın kendisi `foreign_keys` içinde.

**Adsız kısıtlar.** SQL Server, adı verilmeden bildirilen her kısıta rastgele bir ad verir (`PK__orders__3213E83F…`, `DF__…`). Bu adlar anahtar olarak kullanılsaydı iki özdeş tablo farklı görünürdü. Bu yüzden böyle kısıtlar ne olduklarıyla adlandırılıyor:

- birincil anahtar: `index primary key`;
- unique kısıt: `index unique [a],[b]`;
- varsayılan: `constraint default [sütun]`;
- check kısıtı: `constraint check [sütun] <tanımın SHA-256'sı>`;
- foreign key: `([a]) [tablo]([x])`. Hedef başka bir şemadaysa şema adı da yazılıyor.

Aynı sütunlarda iki adsız unique kısıt aynı ada düşer ve o şemanın anlık görüntüsü reddedilir. Bu çok seyrek bir durum.

Anlık görüntü yalnız SQL Server 2022 ve sonrasında alınıyor, çünkü katalogdan okunan `ledger_type` gibi sütunlar daha eski sürümlerde yok. Eski sürümde anlık görüntü açık bir hata mesajıyla reddediliyor.

Sütunun `type` alanı katalogdaki yazımdır, örneğin `nvarchar(10)`, `decimal(9,2)`, `varchar(max)`; takma türlerde `şema.ad`. `options` alanı üç metinden oluşan bir JSON dizisidir:

1. `IDENTITY(seed,artış)`, `ROWGUIDCOL`, `SPARSE`, `PERSISTED`, `HIDDEN`, `MASKED` gibi işaretler;
2. hesaplanan sütunun ifadesi;
3. collation.

SQL Server kataloğu tutarlı bir anlık görüntüyle okunamıyor. Bu yüzden nesne listesi, her nesnenin son değişme zamanıyla birlikte başta ve sonda okunuyor. Arada değişen bir şema reddediliyor.

Oturumun göremediği bir tanım boş bir facet olarak yazılıyor ve tablosuna sınırlama ekleniyor: tetikleyicide `triggers`, öteki tanımlarda `definitions`. Anlık görüntü yalnız oturumun veritabanında `VIEW DEFINITION` izni ve her ilişkide `SELECT` izni varsa tam sayılıyor (`scope_complete`).

## Uygulamada şema görüntüsü ve karşılaştırma (2. aşama)

Uygulama artık SQL Server bağlantısında şema anlık görüntüsü istiyor (`supports_schema_snapshot`). Böylece iki şey açılıyor:

- Şema diyagramı. Varsayılan şema `dbo`.
- Diyagramdaki bir tabloyu başka bir bağlantıyla karşılaştırma.

Karşılaştırma bütün farkları gösteriyor. Migration önizlemesi ise SQL Server için "henüz yok" notunu gösteriyor. Önizleme her değişikliği elle yapılacak iş (`OtherChanges`) olarak sınıflandırıyor, hiçbir SQL üretmiyor.

Arayüz akışı, yani diyagramın açılıp karşılaştırmanın çalışması, testle denenmedi. Test edilenler, SQL Server anlık görüntüsünün yalnız kendi motoru için kabul edilmesi ve uygulamanın bütün testleri.

## Sürücüde migration (3. aşama)

Kaynak tablonun hedeften sonra gelen nullable sütunları hedef tabloya ekleniyor. Bunu yalnız iki anlık görüntü başka hiçbir farkın olmadığını kanıtlarsa yapıyor. Her sütun için tek bir `ALTER TABLE [şema].[tablo] ADD [sütun] <tür> NULL;` çalışıyor.

**Append kanıtı.** Anlık görüntü her tabloya bir `migration_append` ekliyor:

- `structure`: tablonun bütün facet haritasının özeti.
- Her sütunun `declaration`'ı: anlık görüntüdeki alanlar artı ANSI_PADDING, FILESTREAM, XML şeması, column set, graph türü ve takma tür bilgisi.
- `add_type`: yalnız varsayılansız, identity'siz, hesaplanmamış, seçeneksiz, yerleşik türdeki nullable sütunlarda dolu. Etiketler `sqlserver_int`, `sqlserver_decimal`, `sqlserver_nvarchar` gibi. Desteklenen türler: tamsayılar, `bit`, `float`, `real`, `money`, `smallmoney`, `date`, `datetime`, `smalldatetime`, `uniqueidentifier`, `decimal`/`numeric`, `time`/`datetime2`/`datetimeoffset` ve karakter ile ikili türler (`max` dahil). Karakter ve ikili sütunlar ANSI_PADDING ON ile bildirilmiş olmalı.

Şu tablolarda kanıt yok, çünkü sütun eklemek tablonun ötesine uzanıyor:

- temporal tablolar (geçmiş tablosu da değişir);
- bellek içi ve ledger tablolar;
- çoğaltılan ya da yayımlanan tablolar ve CDC ile izlenen tablolar;
- graph, FileTable ve dış tablolar.

**İzin ve kilit.**

- Migration, SQL yazmadaki gibi yalnız yönetilen makine politikasının tam bir kuralıyla izinli (`policy::sqlserver_row_write`). Politika bağlanmadan önce, ilk ifadeden önce ve commit'ten önce okunuyor.
- Etkin bir veritabanı ya da sunucu DDL tetikleyicisi varsa migration `event_triggers` ile duruyor. Bu kontrol her ifadeden önce yineleniyor. Logon tetikleyicileri DDL'de çalışmadığı için sayılmıyor.
- İnceleme, girişin her tabloda `ALTER` izni olup olmadığına bakıyor. İzin yoksa uygulama aşamasında genel bir hatayla düşmek yerine inceleme `requires_review_privileges` ile duruyor.
- Kaynağın anlık görüntüsü, hedefin iki anlık görüntüsü ve ifadeler tek bir 30 saniyelik sürenin içinde kalıyor. Uygulamanın migration için tanıdığı süre 35 saniye.
- Sunucu tetikleyicileri yalnız `VIEW ANY DEFINITION` izniyle görünüyor. Bu izin yoksa, yani tetikleyici olmadığı kanıtlanamıyorsa, migration `requires_review_privileges` ile duruyor.
- Uygulama serializable bir transaction açıyor ve her tabloyu `TABLOCKX,HOLDLOCK` ile kilitliyor. Kilit 2 saniyede alınamazsa sonuç `lock_unavailable`.
- Hedefin anlık görüntüsü kilitten sonra aynı oturumda alınıyor. İfadeler çalıştıktan sonra hedef tablolar kaynakla birebir eşleşmeli. Tablo kimlikleri (`object_id` ve oluşturulma zamanı) ve veritabanı kimliği (broker GUID) de değişmemiş olmalı. Hiçbiri tutmazsa sonuç `stale` ve transaction geri alınıyor.

**Collation.** Eklenen karakter sütunu hedef veritabanının varsayılan collation'ını alıyor. Bu yüzden kaynak sütunun collation'ı hedef veritabanının varsayılanı değilse plan `unsupported_plan` ile reddediliyor. Collation adı ifadeye eklenmiyor.

**Özet.** Özet şunlara bağlı:

- iki bağlantı ve iki şema;
- ortam, adımlar ve ifadeler;
- hedef veritabanının kimliği ve tablo kimlikleri.

Sürüm etiketi `dataflect-sqlserver-migration-v1`.

**Testler.** Canlı test SQL Server 2022'de şunları sınıyor:

- politikasız istek bağlanmadan reddediliyor;
- `VIEW ANY DEFINITION` yokken `requires_review_privileges` dönüyor;
- dört sütunun eklenmesi: inceleme, yanlış özetle `stale`, uygulama, hedefin kaynakla eşleşmesi, aynı özetle ikinci uygulamada `stale`;
- incelemeden sonra hedefe dizin eklenince `stale`, sütun eklenmiyor;
- veritabanı DDL tetikleyicisi varken inceleme de uygulama da `event_triggers` veriyor;
- başka bir oturum tabloyu kilitlerken `lock_unavailable` dönüyor ve sütun eklenmiyor; kilit kalkınca aynı özetle uygulama başarılı;
- farklı collation'lı sütunda `unsupported_plan`;
- temporal tabloda `unsupported_plan`;
- adsız PK, varsayılan, check, unique ve foreign key'i olan özdeş tablolara sütun ekleniyor;
- `ALTER` izni olmayan tabloda `requires_review_privileges`;
- sunucu düzeyinde bir DDL tetikleyicisi varken `event_triggers`;
- başka bir veritabanındaki kaynaktan aynı adlı şemaya `datetime` ve `money` sütunları ekleniyor, ardından iki tablo birebir eşleşiyor.

Kilit testi, öteki oturumun kilidi aldığını `sys.dm_tran_locks` üzerinden bekliyor. Sabit bir bekleme süresine dayanmıyor.

Uygulama, anlık görüntüdeki `sqlserver_*` etiketlerini tanıyor ve türü katalog yazımından yeniden kuruyor. Uygulamada migration önizlemesi ve uygulama düğmesi 4. aşamada gelecek.

## Uygulamada migration (4. aşama)

Karşılaştırma ekranı SQL Server için de migration önizlemesi, inceleme ve uygulama sunuyor.

- **Önizleme:** sürücünün ifadeleriyle bayt bayt aynı SQL'i üretiyor: `ALTER TABLE [şema].[tablo] ADD [sütun] <tür> NULL;`. Adlardaki `]` ikileniyor. İnceleme yanıtındaki ifadeler önizlemeyle karşılaştırılıyor, eşleşmezse inceleme reddediliyor.
- **Hangi sütunlar eklenebiliyor:** sürücüyle aynı kural. Sütun nullable olmalı; varsayılanı, identity'si ve hesaplaması olmamalı. Collation yalnız karakter türlerinde dolu olmalı. Kaynak ile hedef tablonun facet'leri tamamen eşit olmalı. Collation'ın hedef veritabanının varsayılanıyla aynı olup olmadığını uygulama bilemiyor; bunu sürücü denetliyor.
- **Yazma izni:** önizleme, inceleme ve uygulama, SQL Server için SQL yazmadaki gibi yönetilen makine politikasının tam kuralını istiyor (`allows_sql_write`, `sql_write_profile`).
- **Uygulama:** tek bir transaction ve tek bir sonuç, PostgreSQL'deki gibi.
- **Hata mesajları:** izin hatası, gereken izinleri (`ALTER`, `VIEW ANY DEFINITION`, `VIEW DEFINITION`) sayıyor. Tetikleyici hatası, veritabanı ya da sunucu DDL tetikleyicilerini anıyor.

**Kapı düzeltmesi.** Uygulamanın, sürücüyü başlatmadan önce her SQL Server isteğine uyguladığı kapı (`validate_wire`) şema adı, migration ya da SQL yazma taşıyan istekleri reddediyordu. Bu yüzden 2. aşamanın diyagramı ve karşılaştırması da, `a311d9e`'deki SQL yazma da uygulamadan sürücüye hiç ulaşmıyordu. Testler bunu yakalamamıştı, çünkü istekleri kuruyor ama kapıdan geçirmiyorlardı. Artık kapı şunları kabul ediyor:

- tek, geçerli bir şema adıyla anlık görüntü;
- salt okunur bağlantıdan inceleme, yazılabilir bağlantıdan uygulama (migration ve SQL yazma için);
- yalnız doğrudan bağlantılar.

Testler bu istekleri kapıdan da geçiriyor.

**Testler:** önizleme ve istek birim testleri; driver'dan alınmış gerçek SQL Server anlık görüntüsüyle önizleme; ayrı bir süreçte sahte sürücüyle çalışan uçtan uca arayüz testi (diyagram, karşılaştırma, önizleme, inceleme, uygulama, yeniden karşılaştırma). Gerçek bir SQL Server'a karşı arayüz akışı ve gerçek pencere denenmedi.

## TDS okuyucusunda düzeltme

Parametreli her sorgu `sp_executesql` içinde çalışıyor. Bu sorgunun hataları, çağrıyı bitiren DONEPROC'tan önce geliyordu ve okuyucu onları atıyordu, yani hatalı bir sorgu boş sonuç gibi görünüyordu. Bu açık, anlık görüntü sorgusundaki bir collation çakışmasıyla ortaya çıktı.

Artık bu hatalar sunucu hatası olarak dönüyor. SQL Server'ın bütün canlı testleri, kayıtlı Go yanıtlarıyla karşılaştırmalar dahil, değişmeden geçiyor.

## Testler

Canlı test, SQL Server 2022'de gerçek bir şemanın anlık görüntüsünü alıyor ve şunları sınıyor:

- sütun türleri, identity ve hesaplanan sütun seçenekleri, varsayılan, birleşik birincil anahtar sırası;
- `ON DELETE CASCADE`'li foreign key ve görünüm;
- facet adları.

Ayrıca beş değişikliğin her biri yalnız kendi facet'ini değiştiriyor:

- dizini azalan sırayla yeniden oluşturmak;
- görünümü değiştirmek;
- tetikleyiciyi kapatmak;
- check kısıtını güvenilmez yapmak;
- kilit yükseltmeyi değiştirmek.

Okunamayan bir şema hata veriyor.
