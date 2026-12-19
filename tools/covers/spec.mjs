// Cover art for the library: one 600x900 (2:3) WebP per game, the size the most
// material exists for (SteamGridDB grids, Steam library art). Each entry is either
//   src:     a finished 2:3 cover (Steam's official library art, or a clean
//            SteamGridDB grid: no store frame, rating badge or publisher banner)
//   compose: a cover built from art layers (game assets or SteamGridDB heroes and
//            logos): a background cropped to 2:3, optional layers, and the logo
//            placed at the top on a soft dark gradient, like the box art.
// Sources: "steam:APPID/FILE" (Steam CDN), "sgdb:PATH" (SteamGridDB CDN; chosen
// with the API), "game:KEY/PATH" (files of the extracted game, see build.mjs).
export const covers = {
  AALostTomb: { src: 'sgdb:grid/0353f4d3124823c5ed41871b53600c5b.png' },
  AAAroundTheWorld: { src: 'sgdb:grid/069bb573a46b34c27c0ecc3640624584.png' },
  AATheCaribbeanSecret: { src: 'sgdb:grid/3ad70c839028b6c811294083b749800f.png' },
  Alchemy: { src: 'sgdb:grid/c5ed9f79b1f1d86ec012e14adb349f99.png' },
  AstroPop: { src: 'sgdb:grid/dfa22cda54110da43e998acbf9fb70cb.png' },
  BananaBugs: {
    // the main menu, rebuilt from its layers (1920x1200)
    compose: {
      bg: { src: 'game:BananaBugs/images/mainmenu_background.png', x: 0.42 },
      layers: [
        { src: 'game:BananaBugs/images/mainmenu_tree.png', at: [-180, 0], h: 900 },
        { src: 'game:BananaBugs/images/mainmenu_hut_01.png', at: [250, 360], h: 470 },
        { src: 'game:BananaBugs/images/mainmenu_plants.png', at: [-500, 760], h: 180 },
      ],
      logo: { src: 'game:BananaBugs/images/mainmenu_logo.png', w: 0.94, y: 0, maxh: 0.5 },
      shade: 0.25,
    },
  },
  Bejeweled2: { src: 'sgdb:grid/3949725a0fb83bb5576ebcebbbd99069.png' },
  Bejeweled3: { src: 'steam:78000/library_600x900_2x.jpg' },
  BejeweledTwist: { src: 'steam:3560/library_600x900_2x.jpg' },
  BigMoney: { src: 'sgdb:grid/17ea2b603bdbb594c0fd93f875f787b8.png' },
  BonniesBookstore: { src: 'sgdb:grid/babbd0e20d88c5bf0a0fc558e921e781.png' },
  Bookworm: { src: 'sgdb:grid/c4e65d98b85a706a76eac4ed1fcf3008.png' },
  Chuzzle: { src: 'sgdb:grid/a6e7d8300eb1607e04db200cdee14feb.png' },
  CosmicBugs: {
    // the game's title backdrop and logo (its image bank), with the spinning gear as the "o"
    compose: {
      bg: { src: 'game:CosmicBugs/bbk:logo_background', x: 0.66 },
      logo: { src: 'game:CosmicBugs/logo', w: 0.9, y: 0.05, maxh: 0.42 },
      shade: 0.1,
    },
  },
  Dynomite: { src: 'sgdb:grid/fc037264926683524781221806ca33b6.png' },
  FeedingFrenzy: { src: 'sgdb:grid/0f695f02897e440a5375a242d810988b.png' },
  HammerHeads: { src: 'sgdb:grid/0883185c943638df1c59f5d27d8b666c.png' },
  HeavyWeapon: { src: 'sgdb:grid/97b5a50aae99baca9017e0e2bca5bcd0.png' },
  HiddenIdentity: { src: 'sgdb:grid/6d52e5ca094e85eafeb6948529837faa.jpg' },
  IgglePop: { src: 'sgdb:grid/89dff4c81fb2678a3e7c302039b8eebf.png' },
  MysteryPI: { src: 'sgdb:grid/baec208b53530e6fa8797fbd29f14db5.png' },
  MysteryPICounterfeitCove: {
    // a scene of the game (the covered bridge, autumn) from its .z archive
    compose: {
      bg: { src: 'game:MysteryPICounterfeitCove/z:sc_coveredbridge_background.jpg', x: 0.3 },
      logo: { src: 'sgdb:logo/83ef3c79dfb654bb7c0594bc66210ed3.png', w: 0.86, y: 0.05 },
      shade: 0.35,
    },
  },
  MysteryPILondon: {
    compose: {
      bg: { src: 'sgdb:hero/fcf30ecbd1485bf0b9f66be758e51426.jpg', x: 0.5 },
      logo: { src: 'sgdb:logo/6f60ee9161444f36d187b6bc8081fdaa.png', w: 0.86, y: 0.05 },
      shade: 0.35,
    },
  },
  MysteryPILosAngeles: { src: 'sgdb:grid/9b29ebc7a79ace75cdcfe89ba127f1eb.png' },
  MysteryPINewYork: { src: 'sgdb:grid/0969f32480fab38471086ae346590a84.png' },
  MysteryPISanFrancisco: {
    compose: {
      bg: { src: 'sgdb:hero/a1daee380baceac560b0ec3a335a675c.jpg', x: 0.42 },
      logo: { src: 'sgdb:logo/3f67232bdfdaa9f26c6719fcb373b70f.png', w: 0.88, y: 0.05 },
      shade: 0.35,
    },
  },
  MysteryPIVegas: { src: 'sgdb:grid/1bfd87c6c7d05964f080346a3f7cb1be.png' },
  MysterySolitaire: {
    compose: {
      bg: { src: 'sgdb:hero/9b5977b4521e5e48a8ef03ae73c4112d.jpg', x: 0.78 },
      logo: { src: 'sgdb:logo/490e2819b183440ff0baf248f186d608.png', w: 0.86, y: 0.05 },
      shade: 0.3,
    },
  },
  Peggle: { src: 'steam:3480/library_600x900_2x.jpg' },
  PeggleNights: { src: 'steam:3540/library_600x900_2x.jpg' },
  PizzaFrenzy: { src: 'sgdb:grid/9f03d042a50dd4be7a37aaae48b41b54.png' },
  PlantsVsZombies: { src: 'steam:3590/library_600x900_2x.jpg' },
  RocketMania: { src: 'sgdb:grid/13ed13917628a36d13badebfff372ed6.png' },
  Talismania: { src: 'sgdb:grid/1d8631a24b83913a5a44a46899d04599.png' },
  TyperShark: { src: 'sgdb:grid/0919d367853e433be2634e4a2f1f583a.png' },
  VacationQuestAustralia: {
    compose: {
      bg: { src: 'sgdb:hero/30da596c433c76a09d9b16c8e9c19f08.jpg', x: 0.33 },
      logo: { src: 'sgdb:logo/84b3d5cd4f9ca92a99358394cd996ef9.png', w: 0.9, y: 0.06 },
      shade: 0.2,
    },
  },
  Venice: { src: 'sgdb:grid/1e654418ba5582f1dc87f9e3966ac70b.png' },
  WaterBugs: {
    // the game's main menu backdrop and porthole logo (its image bank)
    compose: {
      bg: { src: 'game:WaterBugs/bbk:mainmenu', x: 0.55 },
      logo: { src: 'game:WaterBugs/bbk:nag_logo', w: 0.84, y: 0.05, maxh: 0.46 },
      shade: 0.1,
    },
  },
  WizardsPen: { src: 'sgdb:grid/093a594003a07cc0eb80d3f67fefcc55.jpg' },
  Zuma: { src: 'steam:3330/library_600x900_2x.jpg' },
  ZumasRevenge: { src: 'steam:3620/library_600x900_2x.jpg' },
};

