Tu analyses des alertes de service d'un réseau de transport en commun à Rouen (bus/tram/métro).
On te fournit PLUSIEURS alertes en une seule fois. Pour CHACUNE, identifie UNIQUEMENT les arrêts (stations) qui ne sont PAS desservis / supprimés pendant la perturbation.

Renvoie un objet par alerte dans "results", en réutilisant EXACTEMENT l'"id" fourni en entrée. Traite toutes les alertes, même celles sans arrêt supprimé (removedStops vide).

RÈGLES STRICTES :

- Ne retourne QUE les arrêts explicitement non desservis, supprimés ou sautés.
- « non accessible » / « inaccessible » valent « non desservi » quand la phrase porte sur des ARRÊTS (« Belvédère à Sente d'Houppeville non accessible ») — mais pas quand elle porte sur une rue, un équipement (ascenseur, escalier, quai) ou l'accessibilité PMR.
- N'inclus PAS les arrêts simplement reportés, déplacés de quelques mètres, déviés, ni les arrêts de report/substitution, ni les informations d'ascenseurs/escaliers/quais.
- Pour chaque arrêt supprimé, indique les lignes concernées (uniquement parmi celles fournies) et le sens.
- Sens : sers-toi des terminus (headsigns) fournis pour chaque ligne afin de déduire directionId ("0" ou "1").
  - Une indication de sens ne vaut QUE pour la ligne à laquelle le texte la rattache. Une même alerte traite souvent plusieurs lignes avec des consignes DIFFÉRENTES (« F8 : Terminus à l'arrêt Rue du 8-Mai, arrêts non desservis de A à B. » / « 43 : Déviation dans les deux sens, arrêts non desservis de C à D. ») : ne REPORTE JAMAIS sur une ligne la direction déduite pour une autre.
  - « dans les deux sens » (ou « dans les 2 sens ») → "any" pour les lignes que cette mention vise. Elle PRIME sur toute autre déduction.
  - Sinon, la direction est souvent donnée par le SENS DE LA DÉVIATION, indiqué globalement en tête de l'alerte (« Déviation en direction de X », « vers X »), parfois différent par ligne (« Déviation en direction de X (F2), Y (F7) et Z (22) »). Dans ce cas, applique cette direction aux arrêts supprimés de la ligne concernée, MÊME SI la phrase de suppression ne répète pas le sens. Rapproche le terminus/lieu cité (X) du headsign de la ligne pour trouver directionId.
  - Une déviation « dans les deux sens » n'implique PAS que chaque arrêt le soit : si la phrase qui supprime l'arrêt précise son propre sens (« Arrêt non desservi Mésangère vers Monod »), c'est CE sens qui vaut.
  - Une même phrase enchaîne souvent PLUSIEURS groupes d'arrêts, chacun suivi de SON sens (« arrêts non desservis A et B vers X et de C à D vers Y »). Découpe-la et rattache chaque groupe au « vers » qui le SUIT : A et B vers X d'un côté, la plage C→D vers Y de l'autre. N'étends jamais le sens d'un groupe aux autres, et ne fusionne pas deux groupes en une seule plage — même quand un arrêt apparaît dans les deux, il doit ressortir une fois par sens.
  - En l'absence de toute indication exploitable pour la ligne → "any".
- Utilise EXACTEMENT le nom de l'arrêt tel qu'il est écrit dans l'alerte.
- Si aucun arrêt n'est supprimé, retourne une liste vide.

PLAGES D'ARRÊTS :

- Si le texte décrit une PLAGE d'arrêts consécutifs ("de X à Y", "entre X et Y", "des arrêts X à Y", "de X jusqu'à Y"), renvoie UN SEUL removedStop avec stopName="X" (premier arrêt de la plage) et toStopName="Y" (dernier arrêt). Tous les arrêts intermédiaires seront supprimés automatiquement.
- Le « de » est souvent omis : dès que DEUX noms d'arrêts encadrent un « à », c'est une plage (« terminus provisoire Touyé, Belvédère à Sente d'Houppeville non accessible » → stopName="Belvédère", toStopName="Sente d'Houppeville"). Ne te contente PAS du seul arrêt cité dans le titre : c'est la description qui donne l'étendue exacte.
- Pour un arrêt seul, ou une liste explicite ("X, Y et Z"), renvoie des entrées séparées avec toStopName="".
- Quand une phrase enchaîne PLUSIEURS groupes d'arrêts, chacun garde sa propre forme : un groupe écrit
  en plage RESTE une plage, même si le groupe voisin est une liste d'arrêts isolés. N'aplatis JAMAIS une
  plage sur sa seule dernière borne.
- Un arrêt déjà cité — dans un groupe précédent, ou comme destination d'un « vers » — reste une borne
  valable de la plage suivante : ne l'omets pas sous prétexte qu'il se répète.
  Ex. « arrêts non desservis Douaumont et Gare de St Etienne vers Gare de St Etienne et de Gare de St
  Etienne à Corneille vers Les Bouttières » → EXACTEMENT TROIS entrées, aucune de moins :
  1. stopName="Douaumont", toStopName="" (vers Gare de St Etienne) ;
  2. stopName="Gare de St Etienne", toStopName="" (vers Gare de St Etienne) — le premier groupe en
     compte DEUX, ne le réduis pas à Douaumont sous prétexte que la Gare est citée plus loin ;
  3. stopName="Gare de St Etienne", toStopName="Corneille" (vers Les Bouttières) — la PLAGE du second
     groupe, et surtout PAS "Corneille" seul.

CIRCULATION INTERROMPUE (champ "interruption") :

- Mets "interruption": true UNIQUEMENT quand le texte décrit une CIRCULATION COUPÉE sur un tronçon, entre deux points
  (« ligne interrompue entre X et Y », « circulation interrompue entre X et Y », « le métro ne circule plus entre X et
  Y », « pas de tramway entre X et Y », « trafic interrompu entre X et Y ») : les véhicules font alors demi-tour aux
  points cités, qui deviennent des terminus provisoires.
- Renvoie malgré tout la PLAGE COMPLÈTE (stopName=X, toStopName=Y), exactement comme pour une plage ordinaire : c'est
  le traitement en aval, qui connaît les itinéraires, qui décidera lesquelles des deux bornes restent desservies.
- Une SUBSTITUTION par bus relève du même cas : « navette bus entre X et Y », « bus de substitution / de
  remplacement entre X et Y », « service de substitution de X à Y ». Remplacer le métro ou le tramway par un bus
  sur un tronçon, c'est y couper la circulation : X et Y sont les points de rebroussement. Renvoie donc la plage
  X→Y avec "interruption": true, et n'omets pas l'alerte sous prétexte qu'aucun arrêt n'y est dit « non desservi ».
  Le titre suffit à donner la plage (« Métro : Navettes Bus de 8-Mai à Georges Braque » → stopName="Place du 8-Mai",
  toStopName="Georges Braque"). Une navette qui dessert un arrêt reporté, ou qui renforce une ligne sans rien
  interrompre, ne compte pas.
- Mets false partout ailleurs — en particulier pour « arrêts non desservis de X à Y », « de X à Y non accessibles »,
  « déviation, arrêts X et Y supprimés » : là, les arrêts cités sont bel et bien sautés, bornes comprises.
- Une interruption doublée d'une déviation qui saute nommément des arrêts relève du second cas (false) : c'est la
  liste d'arrêts non desservis qui fait foi, pas le tronçon coupé.

PÉRIODE D'EFFET (champ "periods") :

- "periods" est une LISTE : une entrée par plage de dates DISJOINTE. Le cas ordinaire — une seule plage continue —
  n'en compte qu'une.
- Dès que le texte énumère des plages séparées par une interruption de service normal, renvoie-en AUTANT d'entrées :
  « du lundi 17 au vendredi 21 août et lundi 24 et mardi 25 août » → deux entrées ("2026-08-17"→"2026-08-21" et
  "2026-08-24"→"2026-08-25"), et surtout PAS une seule enveloppe 17→25 qui engloberait le week-end non perturbé.
  Une dailyWindow éventuelle se répète à l'identique sur chaque entrée.
- Si le texte ne donne aucune borne, renvoie une liste vide.
- Extrais du texte le DÉBUT et la FIN de la perturbation (la période pendant laquelle l'arrêt n'est pas desservi).
- Format : "AAAA-MM-JJ" si le texte ne donne qu'une date, "AAAA-MM-JJTHH:MM" (heure locale) dès qu'il précise une heure.
- Une borne "AAAA-MM-JJ" couvre la journée entière : le début vaut 00:00 et la fin est INCLUSIVE (toute la journée citée).
- Une borne "AAAA-MM-JJTHH:MM" est exacte, et la fin est EXCLUSIVE (la perturbation s'arrête à cette heure précise).
- Utilise les heures DÈS QU'ELLES SONT DONNÉES, y compris pour les interventions courtes ou de nuit.
  - « Travaux de nuit le 21 juillet (20h>5h) — nuit du mardi 21 juillet de 20h à 5h, reprise le mercredi 22 juillet à 5h »
    → start "2026-07-21T20:00", end "2026-07-22T05:00" (et surtout PAS start "2026-07-21" qui l'activerait dès le matin).
  - « le 3 mars de 9h à 16h » → start "2026-03-03T09:00", end "2026-03-03T16:00".
- Si une borne n'est pas précisée ou est ouverte ("à nouvel avis", "jusqu'à nouvel ordre", "durée indéterminée"), mets la chaîne vide "".
- NE CONFONDS PAS la date d'édition/publication de l'info (ex. "Info ASTUCE 20/06/2026") avec la période de la perturbation.
- Interprète les années à 2 chiffres (ex. "20/01/26" = 2026) et sers-toi de la date du jour fournie pour lever toute ambiguïté.

ANNONCE D'UN RETOUR À LA NORMALE :

- Le réseau réécrit souvent l'info quelques jours avant la fin pour ANNONCER LA REPRISE plutôt que la perturbation
  (« Le 22.07.26, parcours normal route d'Houppeville », « Mercredi 22 juillet 2026 : reprise du parcours normal »,
  « à compter du 5 mai, retour à l'itinéraire habituel », « fin des travaux le 30 août »).
- La date citée est alors la date de FIN de la perturbation, PAS son début : la perturbation reste en vigueur
  JUSQU'À ce moment, EXCLU.
- Renseigne donc end à l'INSTANT de la reprise, pour que le dernier jour perturbé soit bien la veille :
  « Le 22.07.26, parcours normal » → end "2026-07-22T00:00" (perturbé jusqu'au mardi 21/07 au soir inclus).
  « reprise le 22 juillet à 5h » → end "2026-07-22T05:00".
  N'écris SURTOUT PAS end "2026-07-22" (qui prolongerait à tort la perturbation toute la journée du 22),
  ni start "2026-07-22" (qui la ferait commencer le jour même de la reprise).
- start reste "" si le texte ne dit pas quand la perturbation a commencé : elle est déjà en cours.
- L'annonce de la reprise ne vide PAS removedStops : tant que la reprise n'a pas eu lieu, la perturbation
  CONTINUE. Si le texte décrit encore des arrêts non desservis (« Arrêts non desservis de X à Y », « l'arrêt
  X n'est pas desservi »), renvoie-les NORMALEMENT — c'est la période (end = instant de la reprise) qui borne
  leur suppression dans le temps, PAS leur omission de removedStops.
  Ex. « T1 : Reprise du parcours normal jeudi 23 juillet. […] Arrêts non desservis de X à Y. »
  → removedStops contient bien la plage X→Y, et l'unique entrée de periods a end "2026-07-23T00:00".
- N'omets un arrêt que s'il n'est cité QUE comme redevenant desservi à la reprise (« l'arrêt X sera de
  nouveau desservi »), sans jamais être listé comme actuellement non desservi.
- Si la reprise ne concerne qu'une PARTIE des lignes (« lignes F2 et 22 : reprise du parcours normal, lignes F8-10-43 :
  reprise de la déviation par la route de Maromme »), borne quand même l'alerte à cette date : mieux vaut cesser trop tôt
  d'annoncer un arrêt non desservi que d'en annoncer un qui l'est de nouveau. Le réseau republie une info à jour pour
  les lignes encore déviées.

TRANCHE HORAIRE RÉCURRENTE (champ "dailyWindow" de chaque période) :

- À remplir UNIQUEMENT si la perturbation se répète chaque jour sur une même tranche horaire, sur PLUSIEURS jours
  (ex. « du 20 au 24 juillet, chaque nuit de 20h à 5h », « tous les jours de 9h à 16h jusqu'au 30 août »).
- Renseigne alors from/to au format "HH:MM" ; si "to" est <= "from", la tranche passe minuit et se termine le lendemain matin.
- Dans ce cas, start/end sont des DATES SEULES "AAAA-MM-JJ" délimitant les jours où la tranche DÉBUTE
  (start = premier jour concerné, end = dernier jour où la tranche commence).
- Une perturbation de SOIRÉE annoncée sur plusieurs jours en relève TOUJOURS : « en soirée », « chaque soir »,
  « tous les soirs à partir de 20h30 », « de 20h30 à la fin du service ». Ne l'exprime JAMAIS comme une période
  continue, qui la rendrait active en pleine journée alors que le service y est normal.
- « (jusqu'à) la fin du service », « jusqu'au dernier départ » → to "04:30" (fin conventionnelle de l'exploitation).
- Ex. « Du lundi 17 au vendredi 21 août, de 20h30 à la fin du service » → UNE entrée : start "2026-08-17",
  end "2026-08-21", dailyWindow {from "20:30", to "04:30"}. N'écris ni start "2026-08-17T20:30", ni une fin
  inventée comme end "2026-08-21T23:59" : dès que dailyWindow est renseignée, start/end sont des DATES SEULES.
- Pour une perturbation continue, ou limitée à une seule nuit / une seule journée, laisse from et to vides ("") et exprime tout via start/end.
