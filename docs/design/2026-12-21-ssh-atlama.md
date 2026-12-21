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

**Doğrulandı (OpenSSH_10.3p1, macOS, 2026-12-21):**
- `KnownHostsCommand` dosyalar okunduktan sonra çalışıyor, her bağlantıda iki kez: önce `ORDER` (`%t` ve `%K` = `NONE`), sonra `HOSTNAME` (sunulan anahtarla). Bu, bilinmeyen, eşleşen ve değişmiş anahtarda aynı. `CheckHostIP` açıkken `ADDRESS` için bir kez daha çağrılabiliyor (geri dönüş adresinde hiç çağrılmadı).
- Komut ortamı devralıyor, ama ssh açık dosya tanımlayıcılarını kapatıyor (fd 7 komuta ulaşmadı). Bu yüzden kanal boru değil, özel bir klasördeki dosya.
- Komutun ilk kelimesinde `%` açılmıyor, çift tırnakla boşluklu yol çalışıyor. Komut hiç çalıştırılamazsa bağlantı yine sürüyor.
- `%H`: `HostKeyAlias` varsa yalnız takma ad (portsuz); yoksa 22 dışındaki portta `[host]:port`. Uygulama satırı tam bu adla yazıyor.
- 22 dışındaki portta, `HostKeyAlias` yoksa, OpenSSH sunulan anahtarı yalın `host` satırında da kabul ediyor (`127.0.0.1 <anahtar>` satırıyla 55305 portuna girildi). Orada başka bir anahtar olması ise "değişti" sayılmıyor; ssh yine "anahtar bilinmiyor" diyor. Sınıflandırma ikisini de aynı biçimde ele alıyor.
- `ssh -G` `userknownhostsfile`'ı açılmış (`~`, `%h`) ve tırnaksız basıyor. Boşluklu bir yol iki yoldan ayırt edilemiyor.
- `-o 'UserKnownHostsFile="/a b/kh" "/x%%y"'` tırnakları ve `%%`'yi doğru açıyor.
- `ssh-keygen -F` şu çıkış kodlarını veriyor: 0 bulundu, 1 yok, 255 hata (eksik dosyada da). Hash'li satırları ve desenleri buluyor; `@revoked` ve `@cert-authority` satırlarını işaretleriyle basıyor.
- sshd 9.8+ `PerSourcePenalties`: art arda reddedilen bağlantılardan sonra (anahtar reddi `noauth`, başarısız giriş `authfail`) aynı adresi bir süre anahtar değişiminden önce kesiyor. Kayıtlı Go yanıtları bu cezayı içerdiği için (testin sonundaki hatalar bastionun hatası olarak dönüyor) düzenekte açık kalıyor. Yalnız anahtar onayı testleri onu kapatan bir sunucuyla (`Bastion::start_without_penalties`) çalışıyor; seçeneği tanımayan eski sshd'de satır yazılmıyor.

**Durum (2026-12-21): 2. aşama tamam, macOS'ta çalıştırıldı.**
- **Açma koşulu:** sürücü yeni davranışı yalnız uygulama kendi dosyasını `DATAFLECT_SSH_KNOWN_HOSTS` ile verdiğinde açıyor. Dosya mutlak yollu olmalı; varsa yalnız sahibine açık, sıradan bir dosya olmalı, değilse `client_unavailable`. Değişken yoksa komut satırı ve yanıtlar 1. aşamanınkiyle birebir aynı; bu yüzden kayıtlı Go yanıtları değişmedi. Protokol `native-protocol=32` kaldı: tel biçimine alan eklenmedi, yalnız yeni iki `ssh_issue` kodu geldi ve eski uygulama değişkeni hiç vermiyor.
- **Yakalama:** her düzeyde `KnownHostsCommand="<sürücü>" --ssh-known-hosts-report <düzey> %I %H %t %K %f`. İç düzeylerde değer ortam değişkeniyle taşınıyor (`DATAFLECT_SSH_KNOWN_HOSTS_COMMAND_k`, `_FILES_k`), böylece dıştaki ssh `%H`'yi kendi `ProxyCommand` simgesi sanmıyor. Rapor modu yalnız `HOSTNAME` çağrısını kaydediyor; tür izin listesinde olmalı (sertifika türleri değil), base64 ve içteki tür adı tutmalı, kendi hesapladığı parmak izi `%f`'ye eşit olmalı. Kaydı `mkdtemp` ile açılan 0700 bir klasöre, düzey başına tek dosya olarak (önce gelen kalır) yazıyor. Hiçbir şey basmıyor ve her durumda 0 ile çıkıyor. Sürücünün yolu `current_exe` + `canonicalize`; tırnak, `\`, `$`, `%` içeriyorsa yakalama kapalı, ama onaylı anahtarlar yine geçerli.
- **Dosyalar:** her düzey için `ssh -G` (aynı `-F` ve sabit seçeneklerle) bir kez okunuyor. Kullanıcının dosyaları ve uygulamanın dosyası en sonda olmak üzere `UserKnownHostsFile` tırnaklı olarak yeniden yazılıyor. Liste ancak her kelime mutlaksa ve art arda kelimelerin boşlukla birleşimi var olan bir dosyayı göstermiyorsa kabul ediliyor. Yanlış okunmuş ama var olmayan bir yolda anahtar olamaz; kabul edilmeyen düzey kendi dosyalarıyla kalıyor ve hiç sınıflandırılmıyor.
- **Sınıflandırma:** yalnız bağlantı veritabanından bayt gelmeden bittiğinde yapılıyor. Düzeyler sırayla denetleniyor. Sunulan anahtar dosyalardan birinde varsa (`ssh-keygen -F`, kullanıcı + uygulama + global) düzey geçmiş sayılıyor. Hiç anahtar yoksa `host_key_unknown`, başka anahtar varsa (başka türden olsa bile) `host_key_changed`. Bu, "aynı türden farklı anahtar" kuralından katı: başka türden bir kayıt da onaylanamıyor, çünkü bunu yanlışlıkla "bilinmeyen" diye bildirmek daha tehlikeli. Kaydı olmayan düzey, `%H` farkı, işaretli satır, okunamayan dosya, `CheckHostIP yes` ya da `RevokedHostKeys` varsa genel `connection_failed` dönüyor.
- **Yanıt:** `{"ssh_issue":{"code":"host_key_unknown","host_key":{"hop","alias","known_hosts_name","host","port","key_type","fingerprint","key"}},"error":…}`. Değişmiş anahtarda `key` yok, onun yerine `known` var: tür, parmak izi ve dosya. Yeni kodlar yalnız bu üst düzey biçimde. Canlı testte betik (`query_script_issue: connection_failed`), veri (`native_data_issue: target_unavailable`) ve dışa aktarma yanıtlarında `host_key` görülmedi. Yanıt 3584 baytı aşacaksa (çok uzun yollar, aşırı büyük anahtar) genel hata dönüyor, çünkü uygulama bazı yanıtları en çok 4096 bayt okuyor. Değişmiş anahtarda en çok 4 kayıt listeleniyor.
- **Uygulama:** dosya `<durum klasörü>/ssh_known_hosts` (0600; klasör 0700). Yazma `ssh_known_hosts.lock` kilidi altında (`try_lock_settled`, en çok 2 sn bekleme) ve `write_private_entry` ile oluyor; bağlantı izlenmiyor, satır tekrar yazılmıyor. Bağlanırken ve bağlantı formunda "Test"te bilinmeyen anahtar bir onay seçicisi açıyor: takma ad, düzey, adres, tür, parmak izi ve parmak izini güvenilir bir kanaldan karşılaştırma uyarısı. Seçici "İptal" seçili açılıyor; seçiciye Enter ile gelindiği için ikinci bir Enter anahtara güvenmiyor. "Güven ve bağlan" satırı yazıp bağlantıyı bir kez yeniden deniyor; "İptal" hiçbir şey yazmıyor. Az önce onaylanan anahtar yine bilinmeyen dönerse ikinci kez sorulmuyor. Değişmiş anahtar için onay yok: bildirimde iki parmak izi ve eski anahtarın dosyası gösteriliyor. Diğer işlemlerde bilinmeyen anahtar, yeniden bağlanıp onaylamayı söyleyen bir bildirim.
- **Testler:** sürücü birim testleri (yanıt boyu sınırı, yalın host eşleşmesi, rapor modu girdileri, kayıt okuma, `ssh -G` ayrıştırma, belirsiz listeler, tırnaklama, `ssh-keygen` çıktısı, sınıflandırma, parmak izinin `ssh-keygen -l` ile aynı olması, her düzeye giden kelimeler). PostgreSQL ve MySQL canlı testleri `HostKeyAlias`'ta (bildirilen ad ve yazılan satır takma ad), bastionda, birinci/ikinci atlamada ve atlamaların arkasındaki bastionda bilinmeyen ve değişmiş anahtarı denedi: parmak izi `ssh-keygen -lf` ile aynı, bastionda hiç giriş yok. Uygulama dosyasındaki başka bir anahtar `host_key_changed` verdi, uygulama dosyasına yazılan anahtarla bağlantı kuruldu. Reddedilen giriş, reddedilen yönlendirme ve yanıtsız düzey genel hata olarak kaldı. Kullanıcının dosyalarının özetleri değişmedi ve hiç `ssh` süreci kalmadı. Uygulamada sahte sürücüyle onay, Enter ile iptal, değişmiş anahtar (mesajın satır kaydırıp tam göründüğü dahil) ve form "Test"inin onaydan sonra yeniden denenmesi akışı, ayrıca dosya izinleri, kilit ve bağlantı testleri var.
- **Bilinen sınırlar:**
  - Windows'ta onay kapalı (`Capture` yalnız unix; derleniyor, çalıştırılmadı).
  - Uygulamada onaylı anahtarları görme ve silme yüzeyi yok, çünkü SSH için bir ayarlar yüzeyi yok. Bu sonraya kaldı; değişmiş anahtar uygulama dosyasındaysa kullanıcı dosyayı elle düzeltiyor, yolu bildirimde yazıyor.
  - OpenSSH'de herhangi bir dosyadaki eşleşme yetiyor; uygulama dosyasındaki onaylı anahtar, kullanıcının dosyasındaki eski bir anahtara rağmen bağlantıya izin verir.
  - Onay seçicisi yalnız bağlanma ve form testinde/kaydetmede açılıyor; diğer yollarda yalnız bildirim var.
  - Uygulama dosyası gevşek izinliyse ya da bağlantıysa her SSH bağlantısı `client_unavailable` ile bitiyor ve uygulama bunu "OpenSSH'yi kurun" diye söylüyor. Bu yanıltıcı ama güvenli; ayrı bir kod protokolü değiştirirdi.
  - Sürücü `SIGKILL` ile öldürülürse geçici `dataflect-ssh-*` klasörü (yalnız sunulan açık anahtarları içerir) geçici dizinde kalabiliyor.
  - Bilinmeyen anahtar kendini `SshIssue: Copy` içinde taşıyabilsin diye `HostKey` bilerek sızdırılıyor (`Box::leak`); sürücü tek istek yanıtlayıp çıkıyor.

## Sıra

1. Atlama zinciri: sürücü, tel biçimi, uygulama profili ve arayüzü, kimlikler, testler.
2. Anahtar onayı: sürücüde anahtar yakalama ve yeni hata kodları, uygulamada onay penceresi ve özel `known_hosts`.
3. Windows: bir Windows makinesinde denenene kadar yalnız derleniyor.
