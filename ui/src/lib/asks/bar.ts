/** One button of the review action bar. */
export interface BarAction {
	readonly id: string;
	readonly label: string;
	readonly glyph: string;
	readonly aria?: string;
	readonly primary?: boolean;
	readonly disabled?: boolean;
	readonly reason?: string;
	readonly width: string;
	readonly onclick: () => void;
}
