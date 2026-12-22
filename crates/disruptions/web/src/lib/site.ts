import type { SiteDto } from "@dto";
import { createContext, useContext } from "react";

/** Le réseau que gère cette interface, connu avant que rien ne s'affiche (cf. `AppShell`). */
export const SiteContext = createContext<SiteDto | null>(null);

export function useSite(): SiteDto {
	const site = useContext(SiteContext);
	if (site === null) throw new Error("useSite s'emploie sous AppShell.");
	return site;
}

/** L'adresse de son logo, relative à la racine de l'interface (cf. `<base>`). */
export const LOGO_URL = new URL("logo", document.baseURI).href;

/** Le réseau d'un identifiant du GTFS. */
export const networkOf = (site: SiteDto, id: string): string => site.network ?? id.split(":")[0] ?? id;
