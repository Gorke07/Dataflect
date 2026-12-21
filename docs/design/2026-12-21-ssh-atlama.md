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

**Kurulum:** profilde `ssh_bastion`'dan önce en fazla 3 atlama sunucusu (`ssh_jumps`, sırayla). Sürücü dıştan içe şu komutu kuruyor:

```
ssh <sabit seçenekler> -o ProxyCommand=<iç komut> -W hedef:port -- bastion
iç komut = /usr/bin/ssh <aynı sabit seçenekler> [-o ProxyCommand=<bir içteki>] -W %h:%p -- atlama
```

- Her düzeyde aynı sabit seçenekler var; en içteki düzeyde `ProxyCommand=none`.
- OpenSSH `ProxyCommand`'ı kabukla çalıştırıyor. Ortam temizlendiği için `SHELL=/bin/sh` açıkça veriliyor. Takma adlar zaten `[A-Za-z0-9._-]` ile sınırlı; tırnaklama ve `%` kaçışı (her iç düzeyde `%` iki katına çıkıyor) birim testleriyle sabitleniyor.
- `ssh` yolu her düzeyde mutlak (`/usr/bin/ssh`), `PATH` aranmıyor.
- Akış bırakılınca bütün zincirin öldüğü test ediliyor (artık `ssh` süreci kalmamalı).

**Kimlik:** politika kuralının uç nokta kimliği, migration çiftlerinin eşitliği, kayıtlı sorgu kapsamı ve aktarım kaydı kapsamı bütün zinciri içermeli. Atlama sunucusu olmayan profillerin bugünkü değerleri değişmiyor; tel biçiminde `ssh_jumps` alanı yalnız boş değilse gönderiliyor, böylece kayıtlı Go yanıtları da değişmiyor.

**Sınırlar:** atlama zinciri bugün SSH'nin çalıştığı her yerde çalışıyor (PostgreSQL, MySQL). SSH üzerinden kapalı olan özellikler (yedekleme, geri yükleme, kurtarma işleri, SQL Server) kapalı kalıyor. Windows'ta OpenSSH `ProxyCommand`'ı kabukla değil doğrudan süreç olarak başlattığı için tırnaklama farklı; doğrulanana kadar Windows'ta `ssh_jumps` reddediliyor.

**Testler:** canlı `sshd` düzeneği hem atlama hem bastion olarak kullanılıyor (kendisi üzerinden kendisine bağlanma). Bilinmeyen ve değişmiş anahtar hem ilk atlamada hem bastionda bağlantıyı durdurmalı.

## 2. aşama: sunucu anahtarını onaylama

**Amaç:** bilinmeyen bir sunucu anahtarı ilk bağlantıda kullanıcıya parmak iziyle gösterilsin, kullanıcı onaylarsa uygulamanın kendi `known_hosts` dosyasına yazılsın. Değişmiş bir anahtar asla bu yolla üzerine yazılmasın.

**Anahtarı yakalamak:** OpenSSH'nin hata metnini ayrıştırmak yerine, sunucunun gösterdiği anahtar `KnownHostsCommand` ile yakalanıyor: komut sürücünün kendisi (ayrı bir mod), anahtarı sürücüye bildiriyor ve hiçbir şey yazdırmıyor, yani OpenSSH anahtarı yine bilinmeyen sayıp bağlantıyı kesiyor. Bu, atlama zincirinin içindeki sunucular için de çalışıyor.

**Ayrım:** yeni hata kodları: `host_key_unknown` (takma ad, sunucu, anahtar türü, SHA256 parmak izi) ve `host_key_changed`. Değişmiş anahtarda onay sunulmuyor; kullanıcıya eski ve yeni parmak izi gösterilip dosyayı kendisinin düzeltmesi isteniyor.

**Saklama:** onaylanan anahtar uygulamanın veri klasöründeki özel bir `known_hosts` dosyasına yazılıyor ve `UserKnownHostsFile` ile kullanıcının dosyalarıyla birlikte veriliyor. Kullanıcının `~/.ssh/known_hosts` dosyasına dokunulmuyor.

## Sıra

1. Atlama zinciri: sürücü, tel biçimi, uygulama profili ve arayüzü, kimlikler, testler.
2. Anahtar onayı: sürücüde anahtar yakalama ve yeni hata kodları, uygulamada onay penceresi ve özel `known_hosts`.
3. Windows: bir Windows makinesinde denenene kadar yalnız derleniyor.
