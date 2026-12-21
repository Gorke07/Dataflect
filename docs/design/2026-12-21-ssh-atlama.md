# SSH: atlama zinciri ve sunucu anahtarı onayı

Yol planının 2. adımı (`docs/design/2026-12-21-yol-plani.md`). İki aşama var: önce atlama zinciri (ProxyJump), sonra sunucu anahtarını uygulama içinde onaylama. Windows yolu derleniyor ama çalıştırılamadığı için bu adımda Windows'ta atlama zinciri kapalı kalıyor.

## Bugün

- Sürücü sistemdeki OpenSSH'yi çalıştırıyor (`ssh -W host:port -- alias`); sürecin girişi ve çıkışı veritabanı akışı oluyor (`crates/driver/src/ssh.rs`).
- Profilde tek bir alan var: `ssh_bastion` (bir `~/.ssh/config` takma adı).
- Sabit seçenekler: `BatchMode=yes`, yalnız açık anahtarla giriş, `StrictHostKeyChecking=yes`, yönlendirme ve çoklama kapalı, `ProxyJump=none`, `ProxyCommand=none`.
- Ortam temizleniyor (`env_clear`), OpenSSH'nin hata çıktısı atılıyor, akış bırakılınca süreç öldürülüyor.
- Bilinmeyen anahtar, değişmiş anahtar, başarısız giriş ve reddedilen yönlendirme aynı hatayı veriyor: `connection_failed`.

## 1. aşama: atlama zinciri

**Neden OpenSSH'nin kendi ProxyJump'ı değil:** `-J` ile başlatılan ara `ssh` süreçleri bizim komut satırında verdiğimiz `-o` seçeneklerini almıyor. Ara sunucularda sıkı anahtar kontrolü, BatchMode ve yönlendirme yasağı yalnız kullanıcının ssh yapılandırmasına kalır. Bu yüzden `ProxyJump=none` kalıyor ve zinciri sürücü kendisi kuruyor.

**Doğrulandı (OpenSSH_10.3p1, macOS, 2026-12-21):** `-J` örtük `ProxyCommand`'ı `/usr/bin/ssh -F <yapılandırma> -W '[%h]:%p' <atlama>` olarak kuruyor; komut satırındaki `-o` seçeneklerinden hiçbiri ara sürece geçmiyor. Kanıt: yapılandırmasında `StrictHostKeyChecking accept-new` olan bir atlama takma adı, dış komutta `-o StrictHostKeyChecking=yes -o BatchMode=yes` verildiği hâlde bilinmeyen anahtarı sessizce kabul edip `known_hosts` dosyasına yazdı ve bağlandı. Aynı takma ad sürücünün kurduğu zincirde reddedildi. (`known_hosts`'u boş bir takma ad iki durumda da düşüyor, ayırt edici değil.) Komut satırındaki `ProxyCommand`, kullanıcı yapılandırmasındaki `ProxyJump`/`ProxyCommand`'ın önüne geçiyor; bu da denendi.

**Kurulum:** profilde `ssh_bastion`'dan önce en fazla 3 atlama sunucusu (`ssh_jumps`, sırayla). Sürücü dıştan içe şu komutu kuruyor:

```
ssh <sabit seçenekler> -o ProxyCommand=<iç komut> -W hedef:port -- bastion
iç komut = /usr/bin/ssh <aynı sabit seçenekler> [-o ProxyCommand=<bir içteki>] -W %h:%p -- atlama
```

- Her düzeyde aynı sabit seçenekler var; en içteki düzeyde `ProxyCommand=none`.
- OpenSSH `ProxyCommand`'ı kabukla çalıştırıyor. Ortam temizlendiği için `SHELL=/bin/sh` açıkça veriliyor. Takma adlar zaten `[A-Za-z0-9._-]` ile sınırlı.
- **Planlanandan farklı:** iç komutlar iç içe tırnaklanmıyor. OpenSSH her `-o` değerinin tırnaklarını kabuktan farklı kurallarla denetliyor (tek tırnak içinde `\'`'yi kaçış sayıyor); iki düzeyde, yapılandırma yolunda tırnak varken "invalid quotes" hatası alındı. Bunun yerine yapılandırma yolu (`DATAFLECT_SSH_CONFIG`) ve her derindeki komut (`DATAFLECT_SSH_PROXY_1`, `_2`) ortam değişkeniyle taşınıyor; komutta yalnız `-F "$DATAFLECT_SSH_CONFIG"` ve `-o "ProxyCommand=$DATAFLECT_SSH_PROXY_k"` yazıyor. Kabuk bunları çift tırnak içinde tek kelime olarak açıyor, OpenSSH ise ortam değişkenlerinin içindeki `%`'yi hiç açmıyor. Böylece `%` iki katına çıkarılmıyor: her düzeyde yalnız o düzeyin `'[%h]:%p'`'si var. Komutların tamamı, ortam ve kabuğun her düzeye verdiği kelimeler birim testleriyle sabitlendi.
- `ssh` yolu her düzeyde mutlak (`/usr/bin/ssh`), `PATH` aranmıyor.
- Akış bırakılınca bütün zincirin öldüğü test ediliyor (artık `ssh` süreci kalmamalı).
- **Süreç grubu:** yalnız dıştaki `ssh`'yi öldürmek yetmiyor. Anahtar değişimi sırasında takılan bir iç atlama, ya da karşı ucu kapanmayan bir `-W` yönlendirmesi kendi zaman aşımlarına kadar yaşıyordu (ölçülen 20–35 saniye; boşta bir yönlendirmede `ChannelTimeout` ile iki dakikaya kadar); dıştaki `ssh` kendi bağlantı zaman aşımıyla kendiliğinden çıktığında da öyle. Bu yüzden zincir kendi süreç grubunda çalışıyor ve akış bırakılınca grup `SIGKILL` ile öldürülüyor. Grubun lideri küçük bir `/bin/sh` bekçisi: girişi sürücüye bağlı bir boru, boru kapanınca (sürücü öldürülse bile) grubu öldürüyor. Uygulama sürücüyü grubuyla öldürdüğünde zincir bu sayede yine ölüyor. Atlama olmayan bastion eskisi gibi sürücünün grubunda.

**Kimlik:** politika kuralının uç nokta kimliği, migration çiftlerinin eşitliği, kayıtlı sorgu kapsamı ve aktarım kaydı kapsamı bütün zinciri içermeli. Atlama sunucusu olmayan profillerin bugünkü değerleri değişmiyor; tel biçiminde `ssh_jumps` alanı yalnız boş değilse gönderiliyor, böylece kayıtlı Go yanıtları da değişmiyor.

**Sınırlar:** atlama zinciri bugün SSH'nin çalıştığı her yerde çalışıyor (PostgreSQL, MySQL). SSH üzerinden kapalı olan özellikler (yedekleme, geri yükleme, kurtarma işleri, SQL Server) kapalı kalıyor. Windows'ta OpenSSH `ProxyCommand`'ı kabukla değil doğrudan süreç olarak başlattığı için tırnaklama farklı; doğrulanana kadar Windows'ta `ssh_jumps` reddediliyor.

**Testler:** canlı `sshd` düzeneği hem atlama hem bastion olarak kullanılıyor (kendisi üzerinden kendisine bağlanma). Bilinmeyen ve değişmiş anahtar hem ilk atlamada hem bastionda bağlantıyı durdurmalı.

**Durum (2026-12-21): 1. aşama tamam, macOS'ta çalıştırıldı.**
- Sürücü: `ssh_jumps` (0–3 takma ad; boş dize ve geçersiz takma ad `invalid_alias`; bastion olmadan atlama `invalid_alias`; aynı takma adın tekrarı serbest, iki takma ad zaten aynı sunucuyu gösterebilir ve testler sunucuyu kendisi üzerinden zincirliyor). Windows'ta atlama `client_unavailable` (yalnız derleniyor). Tel biçiminde `ssh_jumps` yalnız boş değilse; protokol `native-protocol=32` kaldı (eski uygulama alanı hiç göndermiyor, yeni alan bilinmeyen bir sürücüye `deny_unknown_fields` yüzünden reddedilerek ulaşır, sessizce düşmez).
- Kimlikler: politika uç noktası (politika dosyasında da `ssh_jumps` anahtarı, yalnız bastion ile, SQL Server'da asla), migration çifti eşitliği, düzen/özet kaynakları, kayıtlı sorgu kapsamı, aktarım kaydı kapsamı, şema uygulama kirası, denetim parmak izi zinciri sırasıyla içeriyor. Atlamasız profillerin değerleri değişiklikten önce hesaplanıp testlerle sabitlendi ve değişmedi; Go yanıtları birebir aynı.
- Uygulama: profil alanı `ssh_jumps` (yüklemede ve kayıtta doğrulanıyor, boşsa yazılmıyor), "Doğrudan bağlan" atlamaları da siliyor, paylaşılan şablonda atlamalı rota sürüm 4 (eski kurulumlar dosyayı reddediyor, bastiona tek başına bağlanmıyor). Bağlantı formunda, güvenlik seçicisinde ve şablon incelemesinde "SSH atlama sunucuları…" ile ekleme (`~/.ssh/config`'ten ya da takma adla), sıralama ve kaldırma.
- Canlı testler: PostgreSQL ve MySQL'de 1, 2, 3 atlama doğrulanmış TLS ile sorgu çalıştırıyor; ilk atlamada ve bastionda bilinmeyen/değişmiş anahtar aynı `connection_failed`; başarıdan, hatadan, takılan anahtar değişiminden ve sürücünün grubunun öldürülmesinden sonra hiç `ssh` kalmıyor; yedekleme atlamayı bastion gibi reddediyor.
- Bilinen sınırlar: PostgreSQL'in 5 saniyelik bağlantı süresi ve dış `ConnectTimeout=5` bütün zincirin el sıkışmalarını kapsıyor; geri dönüş noktasında (loopback) sorun yok, ama yavaş ağlarda üç atlama bu süreyi aşabilir. Zincir ve bekçi yalnız macOS'ta çalıştırıldı; bekçi komutu ve kelime açılımı macOS'taki `/bin/dash` ile de denendi, ama Linux'ta hiç çalıştırılmadı.

## 2. aşama: sunucu anahtarını onaylama

**Amaç:** bilinmeyen bir sunucu anahtarı ilk bağlantıda kullanıcıya parmak iziyle gösterilsin, kullanıcı onaylarsa uygulamanın kendi `known_hosts` dosyasına yazılsın. Değişmiş bir anahtar asla bu yolla üzerine yazılmasın.

**Anahtarı yakalamak:** OpenSSH'nin hata metnini ayrıştırmak yerine, sunucunun gösterdiği anahtar `KnownHostsCommand` ile yakalanıyor: komut sürücünün kendisi (ayrı bir mod), anahtarı sürücüye bildiriyor ve hiçbir şey yazdırmıyor, yani OpenSSH anahtarı yine bilinmeyen sayıp bağlantıyı kesiyor. Bu, atlama zincirinin içindeki sunucular için de çalışıyor.

**Ayrım:** yeni hata kodları: `host_key_unknown` (takma ad, sunucu, anahtar türü, SHA256 parmak izi) ve `host_key_changed`. Değişmiş anahtarda onay sunulmuyor; kullanıcıya eski ve yeni parmak izi gösterilip dosyayı kendisinin düzeltmesi isteniyor.

**Saklama:** onaylanan anahtar uygulamanın veri klasöründeki özel bir `known_hosts` dosyasına yazılıyor ve `UserKnownHostsFile` ile kullanıcının dosyalarıyla birlikte veriliyor. Kullanıcının `~/.ssh/known_hosts` dosyasına dokunulmuyor.

## Sıra

1. Atlama zinciri: sürücü, tel biçimi, uygulama profili ve arayüzü, kimlikler, testler.
2. Anahtar onayı: sürücüde anahtar yakalama ve yeni hata kodları, uygulamada onay penceresi ve özel `known_hosts`.
3. Windows: bir Windows makinesinde denenene kadar yalnız derleniyor.
