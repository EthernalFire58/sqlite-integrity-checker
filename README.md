# sqlite-parcheck

SQLite veritabanı dosyalarının bozuk olup olmadığını **bütün işlemci çekirdeklerini kullanarak** denetler.
SQLite'ın kendi `PRAGMA integrity_check` komutu tek çekirdekle çalışır.

- Dosyayı yalnızca okur, hiçbir zaman değiştirmez.
- Kendi kodunda `unsafe` yoktur; `Cargo.toml` içindeki `unsafe_code = "forbid"` bunu derleyiciye zorunlu tutturur.
  Tek bağımlılığı olan `rayon` ve Rust'ın standart kütüphanesi içeride `unsafe` kullanır.
- SQLite kütüphanesine ihtiyaç duymaz. SQLite yalnızca testlerde, sonuçları karşılaştırmak için kullanılır.

## Kullanım

```
cargo build --release
target/release/sqlite-parcheck veritabani.db
```

| Seçenek | Anlamı |
|---|---|
| `-j N` | iş parçacığı sayısı (varsayılan: çekirdek başına 4, çünkü bir kısmı diski bekler) |
| `-m N` | dosya başına yazdırılacak en fazla hata (varsayılan: 100) |
| `-q` | yalnızca sorunları yazdır |

| Çıkış kodu | Anlamı |
|---|---|
| 0 | bozukluk bulunmadı |
| 1 | bozukluk bulundu |
| 2 | dosya tam denetlenemedi ya da denetim sırasında değişti |

Örnek:

```
users.db: entry ('39ed92cc68b60ffc', 777) in index ix_name matches no row
users.db: row 777 missing from index ix_name
users.db: CORRUPT, 2 errors
```

Başka bir program veritabanına yazarken çalıştırmayın. Araç dosyayı kilitlemez; değişikliği fark ederse
sonucun güvenilmez olduğunu söyler.

## Hız

4 çekirdekli bir makinede, saniye olarak. "SQLite" sütunu büyük önbellek ve mmap ile hızlandırılmış
`PRAGMA integrity_check` (3.55.0) süresidir. "Soğuk", dosyanın önceden belleğe alınmadığı durumdur.

| Veritabanı | SQLite | 1 iş parçacığı | 4 iş parçacığı | 4, soğuk |
|---|---|---|---|---|
| 500 MB, 2,5 milyon satır, 2 indeks | 5,17 | 0,60 | 0,15 | 0,63 |
| 183 MB, 1,5 milyon satır, `WITHOUT ROWID`, 2 indeks | 3,39 | 0,44 | 0,11 | 0,43 |
| 93 MB, 1500 küçük tablo | 0,44 | 0,29 | 0,08 | 0,20 |
| 535 MB, 50 bin büyük blob | 0,06 | 0,11 | 0,03 | 0,28 |

Birinci dosyada SQLite'ın varsayılan ayarlarla süresi 7,85 saniyedir.

Kazancın iki kaynağı var. SQLite her satırı her indekste tek tek arar; bu araç tabloyu ve indeksi birer kez okuyup
özetlerini karşılaştırır. Gerisi çekirdeklerden gelir. İndeksi az, içeriği büyük bloblardan oluşan dosyalarda kazanç
küçüktür. Soğuk dosyada süreyi çoğunlukla disk belirler; tablodaki SQLite süreleri belleğe alınmış dosya içindir.

## Neler denetlenir

- Ağaç yapısı: sayfa türleri, hücre sınırları, çakışan alanlar, sıralama, derinlik, taşma zincirleri
- Kayıp, iki kez kullanılan ve boş sayfalar; auto-vacuum işaretçi haritaları
- Her indeksin tabloyla aynı içeriği taşıdığı, `UNIQUE`, `NOT NULL`, `CHECK`, `STRICT` kuralları
- `WITHOUT ROWID`, koşullu indeksler, `NOCASE`/`RTRIM`, UTF-16, WAL günlüğü

## Neler denetlenmez

Bunların çoğunda çıktıda `note:` satırı görürsünüz:

- İfade üzerine kurulu indekslerin (`lower(ad)` gibi) ve sanal sütunların değerleri; yapıları ve sıra dışındaki
  sütunları denetlenir
- Karmaşık `CHECK` ve `WHERE` koşulları (işlev çağrısı, aritmetik)
- Uygulamanın kendi tanımladığı sıralama kuralları
- FTS ve R-Tree gibi sanal tabloların iç tutarlılığı; bunların alt tabloları denetlenir
- Görünüm ve tetikleyicilerin SQL metni (not yazılmaz)
- Tablo tanımlarının SQL sözdizimi yalnızca kabaca denetlenir (not yazılmayabilir)

Şifreli veritabanları ve yarım kalmış işlemden kurtarma bekleyen dosyalar reddedilir.

İndeks karşılaştırması satır başına 64 bitlik özetle yapılır; bir farkın gözden kaçması kuramsal olarak mümkün, pratikte
beklenmez. Özet kasıtlı saldırıya karşı tasarlanmamıştır.

## Testler

`cargo test --release` sonucu gerçek SQLite ile karşılaştırır:

- 18 elle yazılmış şema ve rastgele üretilen tablo, indeks ve kural tanımları: sağlam dosyada yanlış alarm olmamalı
- bu dosyaların rastgele bozulmuş halleri: SQLite'ın bulduğu hata burada da bulunmalı ya da o nesne için not yazılmalı
- bozulmuş WAL günlükleri ve dosya başlıkları

Daha uzun turlar ve 1 GB'tan büyük dosyalar:

```
FUZZ_ROUNDS=20000 SCHEMA_ROUNDS=2000 FUZZ_SEED=42 cargo test --release
cargo test --release --test sound -- --ignored
```
