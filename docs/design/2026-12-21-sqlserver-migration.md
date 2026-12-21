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
3. **Sürücüde migration:** append kanıtı ve `native-migration-review/apply`. İlk sürümde yalnız nullable, varsayılansız sütunlar eklenecek: `ALTER TABLE … ADD … NULL`, SQL Server'da yalnız meta veri değişikliği. Yazma izni SQL yazmadakiyle aynı sıkılıkta olacak (`policy::sqlserver_row_write`).
4. **Uygulamada migration önizlemesi ve uygulama.**

## Anlık görüntü (1. aşama)

Anlık görüntü bir şemanın tablolarını ve görünümlerini anlatır: sütunlar, birincil anahtar sırası ve foreign key'ler. Öteki bütün tanımlar `facets` içinde SHA-256 özeti olarak yer alır:

- `object definition`: görünümde tanım metni. Tabloda kilit yükseltme, bellek içi, temporal, ledger, CDC, çoğaltma, satır içi metin ayarları, veri alanı (filegroup ya da bölümleme şeması) ve bölüm sıkıştırması.
- `index <ad>`: tür, benzersizlik, filtre, doldurma oranı, kilit ayarları ve sıralı anahtar ve include sütunları.
- `constraint <ad>`: check kısıtları (etkin olup olmadığı ve güvenilirliği dahil) ve varsayılan kısıtlar.
- `trigger <ad>`: etkin olup olmadığı, INSTEAD OF olup olmadığı ve tanımı.
- `foreign key <ad>`: etkin olup olmadığı ve güvenilirliği. Anahtarın kendisi `foreign_keys` içinde.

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
