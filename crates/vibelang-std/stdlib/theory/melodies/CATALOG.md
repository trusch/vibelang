# Score-backed melody catalogue

The standard library ships 13 short, single-line excerpts. Each entry credits the historical edition or manuscript used and an independently checked comparison for pitch and rhythm. The three modules can be imported directly.

| Module under `stdlib/theory/melodies/` | Alias | Callable | Return |
|---|---|---|---|
| `classical.vibe` | `classical` | `ode_to_joy()` | Melody builder |
| `classical.vibe` | `classical` | `fur_elise()` | Melody builder |
| `classical.vibe` | `classical` | `moonlight_sonata()` | Melody builder |
| `classical.vibe` | `classical` | `eine_kleine_nachtmusik()` | Melody builder |
| `classical.vibe` | `classical` | `turkish_march()` | Melody builder |
| `classical.vibe` | `classical` | `canon_in_d()` | Melody builder |
| `folk_songs.vibe` | `folk` | `amazing_grace()` | Note-pattern string |
| `folk_songs.vibe` | `folk` | `auld_lang_syne()` | Note-pattern string |
| `folk_songs.vibe` | `folk` | `greensleeves()` | Note-pattern string |
| `jazz_standards.vibe` | `jazz` | `the_entertainer()` | Note-pattern string |
| `jazz_standards.vibe` | `jazz` | `maple_leaf_rag()` | Note-pattern string |
| `classical.vibe` | `classical` | `hall_mountain_king()` | Note-pattern string |
| `classical.vibe` | `classical` | `swan_lake()` | Note-pattern string |

Attach a builder excerpt to a voice using `classical::ode_to_joy().on(lead).start()`.
Pass a string excerpt to `.notes(...)` in 4/4. The table gives its loop length in quarter beats for `.len(...)`.

| String excerpt | Quarter beats |
|---|---:|
| `folk::amazing_grace()` | 16 |
| `folk::auld_lang_syne()` | 8 |
| `folk::greensleeves()` | 12 |
| `jazz::the_entertainer()` | 8 |
| `jazz::maple_leaf_rag()` | 8 |
| `classical::hall_mountain_king()` | 16 |
| `classical::swan_lake()` | 16 |

## Ode to Joy

`classical::ode_to_joy()` is from Symphony No. 9 in D minor, Op. 125, IV. Allegro assai (“Ode to Joy”) by Ludwig van Beethoven (1770–1827).

- **Primary.** Ludwig van Beethovens Werke, Serie 1 No. 9. Leipzig, Breitkopf & Härtel, [1864], plate B.9. Original orchestral scoring. Digital copy from Biblioteka Uniwersytetu Łódzkiego, IMSLP 516486. Finale mm. 92–99, p. 181 (PDF p. 181), violoncello staff, the upper of the paired low strings. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/516486) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/1/11/IMSLP516486-PMLP1607-Beethoven_Breitkopf_Serie_1_Band_3_B_9_1_%28etc%29.pdf)
- **Comparison.** The Nine Symphonies of Ludwig van Beethoven, No. 9. London, Schott, 1867, plate B. S. 9. Original orchestral scoring. Staatsbibliothek zu Berlin copy, IMSLP 958507. Finale mm. 92–99, pp. 218–219 (PDF pp. 220–221), violoncello staff. Mm. 92–94 fall at the end of p. 218 and mm. 95–99 begin p. 219. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/958507) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/8/8d/IMSLP958507-PMLP1607-beethoven_choral_symphony_schott.pdf)
- **Adaptation.** Use the first low-string statement of the theme in D major at the written cello octave. Drop the double bass, other instruments and phrase slurs. Keep the written half notes and dotted rhythms. Start at m. 92, with no pickup.

## Für Elise

`classical::fur_elise()` is from Bagatelle in A minor, WoO 59 (“Für Elise”) by Ludwig van Beethoven (1770–1827).

- **Primary.** First publication, ed. Ludwig Nohl (1831–1885), Neue Briefe Beethovens. Stuttgart, J. G. Cotta, 1867, pp. 28–33. Original piano version transmitted by Nohl. Beethoven-Haus scan, IMSLP 103834. P. 28 (PDF p. 1), upper staff, pickup and mm. 1–8 through the shortened first ending, first two systems. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/103834) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/e/ed/IMSLP103834-PMLP14377-Beethoven-WoO.059nohl1867.pdf)
- **Comparison.** Kartka z Albumu. Elizy. Kraków, S. A. Krzyżanowski, ca. 1890, plate S.A.K. 288. Original piano version, no identified arranger. Jagiellonian Library scan, IMSLP 799145. P. 3 (PDF p. 3), piano upper staff, pickup and mm. 1–8 through first ending. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/799145) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/b/b9/IMSLP799145-PMLP14377-tiff2pdf_%282%29.pdf)
- **Adaptation.** Place the two sixteenths of the written pickup at beat zero. Play through the first ending once, with its one-quarter-note measure complementing the pickup. Keep upper-staff rests and omit the bass part, pedal and dynamics. Written octave and key.

## Moonlight Sonata

`classical::moonlight_sonata()` is from Sonata quasi una fantasia in C-sharp minor, Op. 27 No. 2, I. Adagio sostenuto (“Moonlight Sonata”) by Ludwig van Beethoven (1770–1827).

- **Primary.** First edition. Vienna, Gio. Cappi e Comp., [1802], plate 879. Original piano scoring. Sibley Music Library scan, IMSLP 15808. I. Adagio sostenuto, p. 2 (PDF p. 2), mm. 1–4, continuous beamed triplet voice. Follow the shared beam across staves at the start of the final triplet of m. 4. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/15808) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/f/f8/IMSLP15808-Beethoven_-_Op.27_No.2_-_Cappi_-_Score.pdf)
- **Comparison.** Sonata Album, Book II, No. 25, eds. Sigmund Lebert (1822–1884) and Hans von Bülow (1830–1894). New York, G. Schirmer, No. 340, 1896 book issue, plate 12589. Musical text bears 1894 copyright and 1923 renewal. Original piano scoring. Internet Archive scan, IMSLP 472524. I. Adagio sostenuto, p. 143 (PDF p. 1), mm. 1–4, continuous beamed triplet voice. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/472524) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/4/49/IMSLP472524-PMLP01458-153_IMSLP363246-PMLP586489-sonataalbumtwent00lebe_bw.pdf)
- **Adaptation.** Use the recognizable opening triplet figure alone at written pitch, with one third of a quarter per note. The octave bass, later cantabile voice, pedal and dynamics are omitted. Treat Cappi’s cross-staff note as part of the continuous triplet voice. The runtime represents each triplet onset and duration to within one 1/65536-quarter-beat tick.

## Eine kleine Nachtmusik

`classical::eine_kleine_nachtmusik()` is from Eine kleine Nachtmusik in G major, K. 525, I. Allegro by Wolfgang Amadeus Mozart (1756–1791).

- **Primary.** Wolfgang Amadeus Mozart holograph, dated 10 August 1787, original string score, IMSLP 562645. The PDF contains facsimile images of the autograph. Fol. 1r (PDF p. 1), I. Allegro, mm. 1–4, top melodic line of the first violin, first four bars of the opening system. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/562645) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/9/9f/IMSLP562645-PMLP5176-Mozart_-_Eine_kleine_Nachtmusik_K.525_-autograph-.pdf)
- **Comparison.** Mozarts Werke, Serie XIII, No. 9, pp. 182–193. Leipzig, Breitkopf & Härtel, 1883, plate W.A.M. 525. Series editors Otto Goldschmidt, Joseph Joachim, Carl Reinecke, Ernst Rudorff and Paul Waldersee. Original string scoring. The available scan is of the historical engraving reproduced in Dover’s 1990 Complete Serenades in Full Score, Series II, IMSLP 914586. Comparison is limited to the notes and rests of the 1883 engraving. 1883 edition p. 182 (Dover p. 225, PDF p. 1), I. Allegro, mm. 1–4, top melodic line of Violino I. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/914586) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/a/aa/IMSLP914586-PMLP5176-mozart_serenade_k.525_dover.pdf)
- **Adaptation.** Use the highest pitch of the opening first-violin chord and the subsequent first-violin line at written pitch. Omit lower chord pitches, other instruments, articulation and dynamics. Keep the quarter rest at the end of m. 4 in the loop. No pickup.

## Turkish March

`classical::turkish_march()` is from Piano Sonata in A major, K. 331/300i, III. Alla Turca (Turkish March) by Wolfgang Amadeus Mozart (1756–1791).

- **Primary.** Mozarts Werke, Serie XX, Sonaten und phantasien für das pianoforte No. 11. Leipzig, Breitkopf & Härtel, 1878, plate W.A.M. 331. Series editors Otto Goldschmidt, Joseph Joachim, Carl Reinecke, Ernst Rudorff and Paul Waldersee, precise editor unidentified. Original piano scoring. Łódź scan, IMSLP 56321. III. Alla Turca, p. 10 (126) (PDF p. 9), piano upper staff, pickup and mm. 1–4. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/56321) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/f/fe/IMSLP56321-PMLP01846-Mozart_Werke_Breitkopf_Serie_20_KV331.pdf)
- **Comparison.** 19 Sonatas for the Piano, Sonata IX, eds. Sigmund Lebert and William Scharfenberg (1819–1895). New York, G. Schirmer, 1893, plate 11142. Original piano scoring with editorial fingering and performance marks. IMSLP 00220. III. Alla Turca, pp. 107–121 sonata extract, PDF p. 13, piano upper staff, pickup and mm. 1–4. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/220) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/5/5e/IMSLP00220-Mozart_-_Piano_Sonata%2C_K_331.pdf)
- **Adaptation.** Place the written four-sixteenth pickup at beat zero. Preserve the A-minor opening phrase, its measured figuration and written octave. Drop the left hand, dynamics and articulation. The eligible Artaria first edition (Vienna, ca. 1784, plate 47, p. 22) uses grace-note notation in parts of this excerpt. The selected independent 1878 and 1893 editions agree on measured rhythm.

## Canon in D

`classical::canon_in_d()` is from Canon in D major for three violins and basso continuo (Canon and Gigue, P. 37) by Johann Pachelbel (1653–1706).

- **Primary.** First Canon publication, transcribed by Gustav Beckmann in “Johann Pachelbel als Kammerkomponist,” Archiv für Musikwissenschaft 1, no. 2 (January 1919), pp. 267–274. Leipzig, Breitkopf & Härtel, as documented by the digitized volume. Beckmann’s transcription is of the manuscript held at the Charlottenburg church music institute. No realized continuo is used. P. 271 (Zenodo/JSTOR PDF p. 6), bottom system headed Canon, mm. 3–6, Violino I. [Edition record](https://digital.sim.spk-berlin.de/viewer/image/783919026-01/285/) · [Score scan](https://zenodo.org/api/records/2377440/files/article.pdf/content)
- **Comparison.** Manuscript copy ca. 1838–1842, Staatsbibliothek zu Berlin, Mus.ms. 16481/8. No known arranger. Headed Canon a 3 Violini con Basso c. di Joh. Pachelbel. IMSLP 346264. Opening recto (PDF p. 1), first system, mm. 3–6, Violino I. The first violin enters after the two opening continuo bars. [Edition record](https://imslp.org/wiki/Special:ReverseLookup/346264) · [Score scan](https://s9.imslp.org/files/imglnks/usimg/5/54/IMSLP346264-PMLP04611-pachelbel_canone_e_giga.pdf)
- **Adaptation.** Begin with the first violin entry at m. 3, at its written octave, and end after m. 6. The two introductory bars of accompaniment are outside the excerpt. Omit the lower strings and continuo. No added octave doubling or harmony.

## Amazing Grace (New Britain)

- **Catalogue.** `folk::amazing_grace()` in `stdlib/theory/melodies/folk_songs.vibe`. Printed tune title “New Britain. C. M.” Traditional American tune, compiled and set by William Walker (1809–1875), with words by John Newton (1725–1807). The excerpt uses the tenor melody only.
- **Primary.** William Walker, *The Southern Harmony, and Musical Companion*, Philadelphia, E. W. Miller, 1847. Library of Congress Amazing Grace excerpt 200038830, p. 8, second staff (tenor), initial half rest and pickup, then first four complete 3/4 bars. [Library of Congress catalogue](https://www.loc.gov/item/2012562428/) · [p. 8 score](https://tile.loc.gov/storage-services/service/music/amazinggrace/200038830/200038830.pdf#page=1)
- **Comparison.** *Original Sacred Harp*, Joseph Stephen James (1849–1931) and the United Sacred Harp Musical Association revision committee, Atlanta, 1911 edition in the August 1921 impression. Emory copy, printed p. 45 top (PDF p. 55), third staff (tenor), same initial rest, pickup and first four full bars. Pitch and duration agree. [Edition and impression](https://imslp.org/wiki/The_Sacred_Harp_(Various)#1911_James_Edition_.22Original_Sacred_Harp.22) · [p. 45 score](https://ks15.imslp.org/files/imglnks/usimg/2/20/IMSLP282717-PMLP214197-sacred_harp_1911_james_11394316.4428.emory.edu.pdf#page=55)
- **Adaptation.** Use the treble-clef tenor positions at written pitch, without doubling or substituting later arrangements. Omit the other voices, words and repeat. Add one grid beat of silence after the 15 source beats to fill the last 4/4 bar.

## Auld Lang Syne

- **Catalogue.** `folk::auld_lang_syne()` in `stdlib/theory/melodies/folk_songs.vibe`. Printed heading “Should auld acquaintance be forgot.” Traditional Scottish air, Robert Burns (1759–1796) text, Leopold Koželuch (1747–1818) voice-and-keyboard setting for George Thomson (1757–1851).
- **Primary.** George Thomson, *A Select Collection of Original Scotish Airs*, third set, 1799, Morgan Library James Fuld copy, engraved p. 68. Lead singer on the upper staff of the second system, pickup after the instrumental introduction and verse mm. 1–4 through the first phrase ending before the next pickup. [Morgan catalogue](https://www.themorgan.org/music-manuscripts-and-printed-music/310446) · [p. 68 score](https://upload.wikimedia.org/wikipedia/commons/d/da/Auld-Lang-Syne-Burns-Kozeluch-1799.png)
- **Comparison.** James Chalmers Dick (1838–1907), *The Songs of Robert Burns*, Henry Frowde, 1903, p. 209, No. 234 “Thomson’s Copy”, first treble system, same pickup and phrase. Pitch, dotted rhythm and the internal rest agree. [Edition](https://imslp.org/wiki/The_Songs_of_Robert_Burns_(Folk_Songs,_Scottish)) · [p. 209 NLS facsimile](https://robertburns.airt.uk/assets/BURNS-ASSET-0220.jpg)
- **Adaptation.** Begin at the vocal pickup. Keep the 2/4 source quarter-note durations, including the double-dotted eighth. Omit words, accompaniment, introduction, chorus and repeats.

## Greensleeves

- **Catalogue.** `folk::greensleeves()` in `stdlib/theory/melodies/folk_songs.vibe`. Primary printed heading “What Child is this?” Traditional English air, historical carol setting edited by Henry Ramsden Bramley (1833–1917) and John Stainer (1840–1901), words by William Chatterton Dix (1837–1898).
- **Primary.** *Christmas Carols New and Old*, combined Series 1 and 2, illustrated edition, Novello, Ewer & Co., London, 1871. No. XIV, first music page (p. 32, the opening leaf before printed p. 33). Upper/lead line, pickup and mm. 1–4 through “sleeping?”, breaking before the pickup to the second phrase. [Edition and hymn catalogue](https://hymnary.org/hymn/CCNO1871/14) · [p. 32 score](https://hymnary.org/page/fetch/CCNO1871/31/low/14) · [edition history](https://hymnologyarchive.squarespace.com/what-child-is-this-greensleeves)
- **Comparison.** William Chappell (1809–1888), *The Ballad Literature and Popular Music of the Olden Time*, vol. I, Chappell and Co., 50 New Bond Street, London, c. 1859 (published in parts 1855–59), harmonized by George Alexander Macfarren (1813–1887), Cornell copy `cu31924022433969`. Printed p. 230 (PDF p. 264), “Tune of Green Sleeves. Oldest copy”, tune at the top of the treble staff, opening pickup and mm. 1–4 to the same point. Pitches and rhythm match through m. 3. In m. 4 the Chappell reading divides Stainer’s dotted quarter into a quarter and a passing eighth. Both reach the same following pitch at the same time. [Imprint and address](https://www.abaa.org/book/1774850844) · [Cornell scan metadata](https://commons.wikimedia.org/wiki/File:Popular_Music_of_the_Olden_Time,_Volume_1.pdf) · [p. 230 score](https://upload.wikimedia.org/wikipedia/commons/0/05/Popular_Music_of_the_Olden_Time%2C_Volume_1.pdf#page=264)
- **Adaptation.** Use the 1871 reading throughout, including its m. 4 dotted quarter. Omit other voices and words. Preserve the 6/8 subdivisions on the quarter-note grid.

## The Entertainer. A Rag Time Two Step.

- **Catalogue.** `jazz::the_entertainer()` in `stdlib/theory/melodies/jazz_standards.vibe`. Scott Joplin (c. 1868–1917), original solo piano.
- **Primary.** St. Louis, John Stark & Son, 1902, first edition plate 10-4, Library of Congress copy scanned as IMSLP #02607, printed p. 2 (PDF p. 2). Select the right-hand top line from the final two sixteenths of intro m. 4 through the tied chord tone in m. 8, ending before the next pair of pickup notes. [Library of Congress catalogue](https://www.loc.gov/item/2023864238/) · [IMSLP edition metadata](https://imslp.org/wiki/The_Entertainer_(Joplin,_Scott)#Scores) · [p. 2 score](https://ks15.imslp.org/files/imglnks/usimg/8/80/IMSLP02607-Joplin_-_The_Entertainer.pdf#page=2)
- **Comparison.** Johns Hopkins, Lester S. Levy Collection 170.129, separately held and digitized copy of the 1902 St. Louis, John Stark & Son standalone edition, plate 10-4. Printed p. 2 (PDF p. 2), same piano line and mm. 4–8. Pitch, duration and ties agree. [Levy catalogue](https://levysheetmusic.mse.jhu.edu/collection/170/129) · [p. 2 score](https://levysheetmusic.mse.jhu.edu/sites/default/files/collection-pdfs/levy-170-129.pdf#page=2)
- **Adaptation.** At simultaneous right-hand notes, use the uppermost note at its printed register. Omit the left hand, dynamics, phrasing, repeats and the rest of the introduction. Preserve the ties across written notes and barlines.

## Maple Leaf Rag

- **Catalogue.** `jazz::maple_leaf_rag()` in `stdlib/theory/melodies/jazz_standards.vibe`. Printed title “Maple Leaf Rag.” Scott Joplin (c. 1868–1917), original solo piano.
- **Primary.** Sedalia, John Stark & Son, 1899, first edition with cover, IMSLP #270188. Printed p. 3 (PDF p. 2), uppermost right-hand notes, first four full 2/4 bars at the repeat sign after the left-hand pickup. [IMSLP first-edition metadata](https://imslp.org/wiki/Maple_Leaf_Rag_(Joplin,_Scott)#Scores) · [p. 3 score](https://ks15.imslp.org/files/imglnks/usimg/9/98/IMSLP270188-PMLP06700-Maple_Leaf_Rag.pdf#page=2)
- **Comparison.** Johns Hopkins, Lester S. Levy Collection 171.088, separately held and digitized Sedalia, John Stark & Son copyright-1899 piano print. First music page (PDF p. 2), same right-hand line and mm. 1–4. Pitch, duration, rests and ties agree. [Levy catalogue](https://levysheetmusic.mse.jhu.edu/collection/171/088) · [PDF p. 2 score](https://levysheetmusic.mse.jhu.edu/sites/default/files/collection-pdfs/levy-171-088.pdf#page=2)
- **Adaptation.** Omit the introductory left-hand pickup, the left hand throughout, lower right-hand octave duplicates, dynamics and repeats. Retain the rests in the selected four bars.

## In the Hall of the Mountain King

- **Catalogue.** `classical::hall_mountain_king()` in `stdlib/theory/melodies/classical.vibe`. Edvard Grieg (1843–1907), *Peer Gynt*, Suite No. 1, Op. 46, movement IV. Printed heading “In der Halle des Bergkönigs.” French heading “Dans la halle du roi de montagne.”
- **Primary.** Grieg’s solo-piano arrangement, Leipzig, Edition Peters, plate 7190, n.d. [historical engraving published 1888, scan catalogued ca. 1890], edited by Adolf Ruthardt (1849–1934), IMSLP #36764. Printed p. 12 (PDF p. 12), upper bass-clef piano staff, mm. 2–5 after the introductory octave with fermata. [IMSLP edition metadata](https://imslp.org/wiki/Peer_Gynt_Suite_No.1,_Op.46_(Grieg,_Edvard)#For_Piano_(Grieg)) · [p. 12 score](https://ks15.imslp.org/files/imglnks/usimg/9/94/IMSLP36764-PMLP02533-Grieg_Peer_Gynt_Suite_I_Op.46_Peters_7190.pdf#page=12)
- **Comparison.** Grieg’s holograph of his two-hand piano version, signed date 21 January 1888 at the end of the manuscript, Bergen Public Library Grieg Collection, IMSLP #810457. Manuscript p. 14 (PDF p. 13), first system, upper bass-clef staff, corresponding mm. 2–5. Pitch and nominal duration agree, including the written cancellations in m. 3. [Bergen scan metadata](https://imslp.org/wiki/Peer_Gynt_Suite_No.1,_Op.46_(Grieg,_Edvard)#For_Piano_(Grieg)) · [MS p. 14 score](https://ks15.imslp.org/files/imglnks/usimg/6/6a/IMSLP810457-PMLP2533-stor_46_klaver.pdf#page=13)
- **Adaptation.** Begin with the low theme, immediately after the fermata introduction. Preserve written register and nominal durations. Omit the accompaniment, accents and duration changes for staccato. Source event data retains the spelling of E-sharp, which the module emits as its equal-tempered equivalent F.

## Swan Lake

- **Catalogue.** `classical::swan_lake()` in `stdlib/theory/melodies/classical.vibe`. Pyotr Ilyich Tchaikovsky (1840–1893), *Le Lac des cygnes / Лебединое озеро*, Op. 20, Act II, No. 10. Printed movement heading “Сцена. № 10. Scène.”
- **Primary.** Tchaikovsky’s original version A, Moscow, P. Jurgenson, first orchestral-score edition n.d. [1895], plate 4432, Russian State Library copy IMSLP #535915. No. 10, pp. 223–224 (PDF pp. 230–231), Oboe I, sequence mm. 2–5. [Edition history](https://en.tchaikovsky-research.net/index.php?title=Swan_Lake) · [pp. 223–224 score](https://ks15.imslp.org/files/imglnks/usimg/b/b1/IMSLP535915-PMLP09904-Tchaikovsky-Op20.FSJ.pdf#page=230)
- **Comparison.** Nikolay Kashkin (1839–1920), composer-era piano reduction of version A, Moscow, P. Jurgenson, n.d. [1877], plate 2950, IMSLP #1054921. Act II opening scene, printed p. 64 (PDF p. 59), upper piano staff, matching mm. 2–5. Concert pitch, rhythms and held notes agree for the line. Kashkin’s score numbers the scene locally at the start of Act II. [Piano edition metadata](https://imslp.org/wiki/Swan_Lake_(Complete_Ballet)_(Tchaikovsky,_Pyotr_Ilyich)#For_Piano_(Kashkin)) · [p. 64 score](https://ks15.imslp.org/files/imglnks/usimg/f/f7/IMSLP1054921-PMLP9904-Tchaikovsky_Swan_lake_piano_score.pdf#page=59)
- **Adaptation.** Begin with the first oboe entry after its full-bar opening rest. Omit other orchestral parts, dynamics and phrase slurs. Retain the m. 5 tie.
